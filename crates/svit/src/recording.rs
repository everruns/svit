//! Recorded model and port observations, and offline replay of them.
//!
//! A [`Recorder`] wraps a live [`Reasoner`] and [`HttpTransport`] and keeps
//! every response they return. A [`Replay`] serves those responses back with no
//! network, so a real-model session can run again deterministically in CI.
//!
//! ```
//! use svit::{Recorder, Recording, Replay};
//!
//! let recorder = Recorder::new();
//! // svit builder: .reasoner(recorder.reasoner(live_reasoner))
//! let saved = recorder.recording().to_json();
//!
//! let replay = Replay::new(Recording::from_json(&saved)?);
//! assert_eq!(replay.remaining(), (0, 0));
//! replay.finish()?;
//! # Ok::<(), svit::RecordingError>(())
//! ```

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use everruns::{ChatDriver, LlmCallConfig, LlmCompletionMetadata, LlmResponse, LlmResponseStream};
use everruns_contracts::error::{AgentLoopError, Result as LlmResult};
use everruns_contracts::message::{Message as LlmMessage, MessageRole as LlmMessageRole};
use everruns_contracts::runtime_provider::ProviderEndpoint;
use everruns_contracts::tool_types::ToolCall;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{HttpRequest, HttpResponse, HttpTransport, HttpTransportError, Reasoner};

/// Recording format written by this version of Svit.
pub const RECORDING_FORMAT: u32 = 1;

/// Largest recording [`Recording::from_json`] accepts, in bytes.
pub const MAX_RECORDING_BYTES: usize = 64 * 1024 * 1024;

/// Failure to load, replay, or complete a recording.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RecordingError {
    /// The recording is not valid JSON of the expected shape.
    #[error("invalid recording: {0}")]
    Invalid(String),
    /// The recording was written in a format this version cannot read.
    #[error("unsupported recording format {0}")]
    UnsupportedFormat(u32),
    /// The recording exceeds [`MAX_RECORDING_BYTES`].
    #[error("recording exceeds {MAX_RECORDING_BYTES} bytes")]
    TooLarge,
    /// The recording holds no model call, so it names no model to replay.
    #[error("recording holds no model call")]
    NoModel,
    /// A replayed run made a request the recording does not hold.
    #[error("replay diverged: {0}")]
    Diverged(String),
    /// A replayed run ended before it used every recorded observation.
    #[error("replay left {model} model and {http} HTTP observations unused")]
    Unused {
        /// Unused model observations.
        model: usize,
        /// Unused HTTP observations.
        http: usize,
    },
}

/// The nondeterministic observations of one run, in the order they were made.
///
/// Requests are stored as digests; request headers and provider credentials
/// are never stored. Responses are stored in full, so a recording can hold
/// sensitive data that a model or service returned.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Recording {
    format: u32,
    #[serde(default)]
    model: Vec<ModelObservation>,
    #[serde(default)]
    http: Vec<HttpObservation>,
}

/// One model response and the digest of the conversation that produced it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct ModelObservation {
    provider: String,
    model: String,
    request: String,
    text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reasoning: Vec<everruns::ReasoningContentPart>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    finish_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    completion_tokens: Option<u32>,
}

/// One HTTP response and the digest of the request that produced it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct HttpObservation {
    method: String,
    url: String,
    request: String,
    #[serde(flatten)]
    outcome: HttpOutcome,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum HttpOutcome {
    Response {
        status: u16,
        headers: BTreeMap<String, String>,
        body: Vec<u8>,
    },
    Error(String),
}

impl Recording {
    /// Returns the number of recorded model and HTTP observations.
    pub fn len(&self) -> (usize, usize) {
        (self.model.len(), self.http.len())
    }

    /// Returns whether the recording holds no observation.
    pub fn is_empty(&self) -> bool {
        self.model.is_empty() && self.http.is_empty()
    }

    /// Serializes the recording as pretty-printed JSON.
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("recordings serialize")
    }

    /// Parses a recording, rejecting oversized input and unknown formats.
    pub fn from_json(json: &str) -> Result<Self, RecordingError> {
        // THREAT[TM-AUD-003]: A recording is untrusted input; bound it before
        // parsing and refuse formats this version does not understand.
        if json.len() > MAX_RECORDING_BYTES {
            return Err(RecordingError::TooLarge);
        }
        let recording: Self = serde_json::from_str(json)
            .map_err(|error| RecordingError::Invalid(error.to_string()))?;
        if recording.format != RECORDING_FORMAT {
            return Err(RecordingError::UnsupportedFormat(recording.format));
        }
        Ok(recording)
    }
}

/// Captures model and HTTP responses while a run uses live services.
///
/// Clones share one recording, so one recorder can wrap the session reasoner,
/// a nested model port, and an HTTP transport together.
#[derive(Clone, Default)]
pub struct Recorder {
    recording: Arc<Mutex<Recording>>,
}

impl Recorder {
    /// Creates an empty recorder.
    pub fn new() -> Self {
        Self {
            recording: Arc::new(Mutex::new(Recording {
                format: RECORDING_FORMAT,
                ..Recording::default()
            })),
        }
    }

    /// Wraps a live reasoner so each completed model response is recorded.
    ///
    /// The wrapped provider takes the portable request path: provider-side
    /// conversation state, native compaction, and native async tool results
    /// are off, because a replay cannot reproduce them.
    pub fn reasoner(&self, reasoner: Reasoner) -> Reasoner {
        let provider = reasoner.provider().clone();
        let driver = RecordingDriver {
            inner: provider.clone(),
            model: reasoner.model_id().to_owned(),
            recording: Arc::clone(&self.recording),
        };
        Reasoner::new(
            reasoner.model_id(),
            everruns::Provider::from_driver(provider.id().clone(), Arc::new(driver))
                .with_driver_id(provider.driver_id()),
        )
    }

    /// Wraps a live HTTP transport so each outcome is recorded.
    pub fn http(&self, transport: impl HttpTransport + 'static) -> RecordingHttpTransport {
        RecordingHttpTransport {
            inner: Box::new(transport),
            recording: Arc::clone(&self.recording),
        }
    }

    /// Returns a copy of everything recorded so far.
    pub fn recording(&self) -> Recording {
        self.recording.lock().expect("recording lock").clone()
    }
}

/// Serves a [`Recording`] back with no network access.
///
/// A model request is answered by the earliest unused observation with the
/// same conversation digest, an HTTP request by the earliest unused
/// observation with the same method, URL, and body digest. A request the
/// recording does not hold fails closed as [`RecordingError::Diverged`].
#[derive(Clone)]
pub struct Replay {
    state: Arc<Mutex<ReplayState>>,
}

struct ReplayState {
    model: Vec<Option<ModelObservation>>,
    http: Vec<Option<HttpObservation>>,
    divergence: Option<String>,
    first_model: Option<(String, String)>,
}

impl Replay {
    /// Creates a replay over one recording.
    pub fn new(recording: Recording) -> Self {
        let first_model = recording
            .model
            .first()
            .map(|call| (call.provider.clone(), call.model.clone()));
        Self {
            state: Arc::new(Mutex::new(ReplayState {
                model: recording.model.into_iter().map(Some).collect(),
                http: recording.http.into_iter().map(Some).collect(),
                divergence: None,
                first_model: first_model.clone(),
            })),
        }
    }

    /// Returns a reasoner that answers from the recording.
    ///
    /// It reports the provider and model of the first recorded model call.
    pub fn reasoner(&self) -> Result<Reasoner, RecordingError> {
        let (provider, model) = self
            .state
            .lock()
            .expect("replay lock")
            .first_model
            .clone()
            .ok_or(RecordingError::NoModel)?;
        let driver = ReplayDriver {
            state: Arc::clone(&self.state),
        };
        Ok(Reasoner::new(
            model,
            everruns::Provider::from_driver(provider, Arc::new(driver)),
        ))
    }

    /// Returns an HTTP transport that answers from the recording.
    pub fn http(&self) -> ReplayHttpTransport {
        ReplayHttpTransport {
            state: Arc::clone(&self.state),
        }
    }

    /// Returns the number of unused model and HTTP observations.
    pub fn remaining(&self) -> (usize, usize) {
        let state = self.state.lock().expect("replay lock");
        (
            state.model.iter().flatten().count(),
            state.http.iter().flatten().count(),
        )
    }

    /// Confirms the run matched the recording: no request diverged and every
    /// observation was used.
    pub fn finish(&self) -> Result<(), RecordingError> {
        if let Some(divergence) = self.state.lock().expect("replay lock").divergence.clone() {
            return Err(RecordingError::Diverged(divergence));
        }
        match self.remaining() {
            (0, 0) => Ok(()),
            (model, http) => Err(RecordingError::Unused { model, http }),
        }
    }
}

/// HTTP transport returned by [`Recorder::http`].
pub struct RecordingHttpTransport {
    inner: Box<dyn HttpTransport>,
    recording: Arc<Mutex<Recording>>,
}

#[async_trait]
impl HttpTransport for RecordingHttpTransport {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, HttpTransportError> {
        let (method, url, digest) = http_key(&request);
        let result = self.inner.send(request).await;
        // THREAT[TM-INF-002]: Only the method, URL, and a body digest identify
        // the request; its headers can carry credentials and are not stored.
        let outcome = match &result {
            Ok(response) => HttpOutcome::Response {
                status: response.status,
                headers: response.headers.clone(),
                body: response.body.clone(),
            },
            Err(error) => HttpOutcome::Error(error.to_string()),
        };
        self.recording
            .lock()
            .expect("recording lock")
            .http
            .push(HttpObservation {
                method,
                url,
                request: digest,
                outcome,
            });
        result
    }
}

/// HTTP transport returned by [`Replay::http`].
pub struct ReplayHttpTransport {
    state: Arc<Mutex<ReplayState>>,
}

#[async_trait]
impl HttpTransport for ReplayHttpTransport {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, HttpTransportError> {
        let (method, url, digest) = http_key(&request);
        let mut state = self.state.lock().expect("replay lock");
        let found = state.http.iter_mut().find(|slot| {
            slot.as_ref().is_some_and(|call| {
                call.method == method && call.url == url && call.request == digest
            })
        });
        match found.and_then(Option::take) {
            Some(call) => match call.outcome {
                HttpOutcome::Response {
                    status,
                    headers,
                    body,
                } => Ok(HttpResponse {
                    status,
                    headers,
                    body,
                }),
                HttpOutcome::Error(_) => Err(HttpTransportError::Transport),
            },
            None => {
                state
                    .divergence
                    .get_or_insert_with(|| format!("unrecorded HTTP request {method} {url}"));
                Err(HttpTransportError::Transport)
            }
        }
    }
}

fn http_key(request: &HttpRequest) -> (String, String, String) {
    let mut hasher = Sha256::new();
    hasher.update(request.body.as_deref().unwrap_or_default());
    (
        request.method.to_ascii_uppercase(),
        request.url.clone(),
        hex(&hasher.finalize()),
    )
}

/// Digests the conversation a model call answers.
///
/// System messages are left out: hosts assemble them from runtime context
/// that does not change the recorded answer, such as instruction formatting.
fn conversation_digest(messages: &[LlmMessage]) -> String {
    let turns: Vec<_> = messages
        .iter()
        .filter(|message| message.role != LlmMessageRole::System)
        .map(|message| {
            serde_json::json!({
                "role": format!("{:?}", message.role),
                "text": message.content.to_text(),
                "tool_calls": message.tool_calls,
                "tool_call_id": message.tool_call_id,
            })
        })
        .collect();
    let mut hasher = Sha256::new();
    hasher.update(serde_json::to_vec(&turns).expect("digest input serializes"));
    hex(&hasher.finalize())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

struct RecordingDriver {
    inner: everruns::Provider,
    model: String,
    recording: Arc<Mutex<Recording>>,
}

#[async_trait]
impl ChatDriver for RecordingDriver {
    async fn chat_completion_stream(
        &self,
        _endpoint: &ProviderEndpoint,
        messages: Vec<LlmMessage>,
        config: &LlmCallConfig,
    ) -> LlmResult<LlmResponseStream> {
        let request = conversation_digest(&messages);
        let response = self
            .inner
            .driver()?
            .chat_completion(self.inner.endpoint(), messages, config)
            .await?;
        let model = if config.model.is_empty() {
            self.model.clone()
        } else {
            config.model.clone()
        };
        self.recording
            .lock()
            .expect("recording lock")
            .model
            .push(ModelObservation {
                provider: self.inner.id().to_string(),
                model,
                request,
                text: response.text.clone(),
                reasoning: response.reasoning.clone(),
                tool_calls: response.tool_calls.clone().unwrap_or_default(),
                finish_reason: response.metadata.finish_reason.clone(),
                prompt_tokens: response.metadata.prompt_tokens,
                completion_tokens: response.metadata.completion_tokens,
            });
        Ok(response.into_stream())
    }

    fn supports_response_format(&self, model: &str) -> bool {
        self.inner
            .driver()
            .is_ok_and(|driver| driver.supports_response_format(model))
    }

    fn supports_parallel_tool_calls(&self, model: &str) -> bool {
        self.inner
            .driver()
            .is_ok_and(|driver| driver.supports_parallel_tool_calls(model))
    }

    fn effective_context_window(&self, model: &str) -> Option<usize> {
        self.inner
            .driver()
            .ok()
            .and_then(|driver| driver.effective_context_window(model))
    }
}

struct ReplayDriver {
    state: Arc<Mutex<ReplayState>>,
}

#[async_trait]
impl ChatDriver for ReplayDriver {
    async fn chat_completion_stream(
        &self,
        _endpoint: &ProviderEndpoint,
        messages: Vec<LlmMessage>,
        _config: &LlmCallConfig,
    ) -> LlmResult<LlmResponseStream> {
        let request = conversation_digest(&messages);
        let mut state = self.state.lock().expect("replay lock");
        let found = state
            .model
            .iter_mut()
            .find(|slot| slot.as_ref().is_some_and(|call| call.request == request));
        let Some(call) = found.and_then(Option::take) else {
            let used = state.model.iter().filter(|slot| slot.is_none()).count();
            let divergence = format!("unrecorded model request after {used} replayed calls");
            state.divergence.get_or_insert_with(|| divergence.clone());
            return Err(AgentLoopError::config(divergence));
        };
        let mut metadata = LlmCompletionMetadata::default();
        metadata.model = Some(call.model);
        metadata.finish_reason = call.finish_reason;
        metadata.prompt_tokens = call.prompt_tokens;
        metadata.completion_tokens = call.completion_tokens;
        let response = LlmResponse {
            text: call.text,
            reasoning: call.reasoning,
            tool_calls: (!call.tool_calls.is_empty()).then_some(call.tool_calls),
            metadata,
        };
        Ok(response.into_stream())
    }

    fn supports_response_format(&self, _model: &str) -> bool {
        true
    }
}
