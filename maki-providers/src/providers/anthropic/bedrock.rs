use std::env;
use std::error::Error;
use std::fmt::Display;
use std::future::Future;
use std::iter;
use std::ops::ControlFlow;
use std::time::{Duration, SystemTime};

use aws_config::Region;
use aws_config::default_provider::credentials::DefaultCredentialsChain;
use aws_config::environment::EnvironmentVariableRegionProvider;
use aws_config::meta::region::RegionProviderChain;
use aws_config::profile::ProfileFileRegionProvider;
use aws_credential_types::Credentials;
use aws_credential_types::provider::ProvideCredentials;
use aws_credential_types::provider::error::CredentialsError;
use aws_sigv4::http_request::{self as sigv4, SignableBody, SignableRequest, SigningSettings};
use aws_sigv4::sign::v4;
use base64::Engine;
use bytes::Bytes;
use futures::{Stream, TryStreamExt};
use maki_config::ThinkingDisplay;
use maki_storage::id::SessionRef;
use reqwest::header::{HeaderName, HeaderValue};
use reqwest::{Client, Request};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{Mutex, OnceCell};
use tokio::time::timeout;
use tracing::{debug, warn};

use crate::headers::header_pairs;
use crate::model::{Model, ModelInfo};
use crate::provider::{BoxFuture, Provider};
use crate::{AgentError, Message, ProviderEvent, RequestOptions, StreamResponse};

use super::shared;

pub(crate) const BEARER_TOKEN_ENV: &str = "AWS_BEARER_TOKEN_BEDROCK";
const SKIP_AUTH_ENV: &str = "CLAUDE_CODE_SKIP_BEDROCK_AUTH";
const BASE_URL_ENV: &str = "ANTHROPIC_BEDROCK_BASE_URL";
const BEDROCK_API_VERSION: &str = "bedrock-2023-05-31";
const MIN_EVENTSTREAM_FRAME: usize = 16;
/// `total_len`, `headers_len` and the prelude CRC, ahead of the headers.
const PRELUDE_SIZE: usize = 12;
/// The message CRC that closes the frame.
const MESSAGE_CRC_SIZE: usize = 4;
const STRING_HEADER_TYPE: u8 = 7;
/// Header value widths by type tag, from the eventstream wire spec: bool true, bool false,
/// byte, short, integer, long, byte array, string, timestamp, uuid. The two arrays carry a
/// `u16` length instead.
const HEADER_VALUE_WIDTHS: [Option<u8>; 10] = [
    Some(0),
    Some(0),
    Some(1),
    Some(2),
    Some(4),
    Some(8),
    None,
    None,
    Some(8),
    Some(16),
];
const DEFAULT_REGION: &str = "us-east-1";
const SIGNING_NAME: &str = "bedrock";
const CONTENT_TYPE: &str = "content-type";
const JSON: &str = "application/json";
const FORBIDDEN: u16 = 403;
/// Temporary credentials are replaced this long before they expire, so a
/// request signed with them cannot outlive them. Credentials that live less
/// than twice as long are replaced halfway instead.
const REFRESH_MARGIN: Duration = Duration::from_secs(5 * 60);
/// Claude Code's limit, for a `credential_process` waiting on input it never
/// gets.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(60);
const INFERENCE_PROFILES_PATH: &str = "/inference-profiles";
const SYSTEM_DEFINED_PROFILES: &str = "SYSTEM_DEFINED";
const CLAUDE_MODEL_MARKER: &str = "anthropic.claude";
const NO_CREDENTIALS_HINT: &str = "set AWS_PROFILE (after `aws sso login` for SSO), AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, or AWS_BEARER_TOKEN_BEDROCK";

fn io_error(kind: std::io::ErrorKind, e: impl Into<Box<dyn Error + Send + Sync>>) -> AgentError {
    AgentError::Io(std::io::Error::new(kind, e))
}

enum Auth {
    /// `AWS_BEARER_TOKEN_BEDROCK`, a Bedrock API key.
    ApiKey(String),
    /// `CLAUDE_CODE_SKIP_BEDROCK_AUTH=1`: the gateway at the base URL signs.
    Gateway,
    /// SigV4 with credentials from the AWS SDK's default chain.
    SigV4(CredentialCache),
}

impl Auth {
    fn name(&self) -> &'static str {
        match self {
            Self::ApiKey(_) => "api key",
            Self::Gateway => "gateway",
            Self::SigV4(_) => "sigv4",
        }
    }
}

/// An empty key counts as unset, as it does for Claude Code.
fn choose_auth(env_key: Option<String>, skip_auth: bool) -> Auth {
    match (env_key.filter(|key| !key.is_empty()), skip_auth) {
        (Some(key), _) => Auth::ApiKey(key),
        (None, true) => Auth::Gateway,
        (None, false) => Auth::SigV4(CredentialCache::default()),
    }
}

pub(crate) fn is_enabled() -> bool {
    env::var("CLAUDE_CODE_USE_BEDROCK").is_ok_and(|v| v == "1")
}

fn resolve_bedrock_top_p() -> Option<f64> {
    // Bedrock is built from the anthropic branch, so it honours the anthropic
    // slug's `top_p`; there is no `bedrock` section to read.
    maki_config::providers::top_p_for(super::SLUG)
}

fn auth_from_env() -> Auth {
    let auth = choose_auth(
        env::var(BEARER_TOKEN_ENV).ok(),
        env::var(SKIP_AUTH_ENV).is_ok_and(|v| v == "1"),
    );
    debug!(auth = auth.name(), "Bedrock auth");
    auth
}

#[derive(Default)]
struct CredentialCache {
    /// Held across a lookup, so requests that arrive meanwhile wait for its
    /// result, and a forget waits for it instead of being overwritten by it.
    state: Mutex<Cached>,
}

#[derive(Default)]
enum Cached {
    #[default]
    Empty,
    Fresh {
        credentials: Credentials,
        /// `None` for credentials that do not expire.
        refresh_at: Option<SystemTime>,
    },
    /// The chain found nothing. Kept until the next re-auth, so each request
    /// does not wait out the instance metadata lookup again.
    Missing(String),
}

impl CredentialCache {
    async fn get<F, Fut>(&self, now: SystemTime, lookup: F) -> Result<Credentials, AgentError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Credentials, CredentialsError>>,
    {
        let mut cached = self.state.lock().await;
        match &*cached {
            Cached::Fresh {
                credentials,
                refresh_at,
            } if refresh_at.is_none_or(|at| now < at) => return Ok(credentials.clone()),
            Cached::Missing(message) => return Err(no_credentials(message)),
            Cached::Fresh { .. } | Cached::Empty => {}
        }
        let error = match lookup().await {
            Ok(credentials) => {
                debug!(expiry = ?credentials.expiry(), "resolved AWS credentials for Bedrock");
                *cached = Cached::Fresh {
                    refresh_at: refresh_at(&credentials, now),
                    credentials: credentials.clone(),
                };
                return Ok(credentials);
            }
            Err(error) => error,
        };
        let message = error_chain(&error);
        if let Cached::Fresh { credentials, .. } = &*cached
            && !expired(credentials, now)
        {
            warn!(error = %message, "refreshing AWS credentials failed, keeping the current ones");
            return Ok(credentials.clone());
        }
        if matches!(error, CredentialsError::CredentialsNotLoaded(_)) {
            *cached = Cached::Missing(message.clone());
        }
        Err(no_credentials(&message))
    }

    async fn forget(&self) {
        *self.state.lock().await = Cached::Empty;
    }
}

fn refresh_at(credentials: &Credentials, now: SystemTime) -> Option<SystemTime> {
    let expiry = credentials.expiry()?;
    let lifetime = expiry.duration_since(now).unwrap_or_default();
    Some(expiry - REFRESH_MARGIN.min(lifetime / 2))
}

fn expired(credentials: &Credentials, now: SystemTime) -> bool {
    credentials.expiry().is_some_and(|expiry| expiry <= now)
}

fn no_credentials(message: &str) -> AgentError {
    AgentError::Config {
        message: format!("no AWS credentials for Bedrock ({message}): {NO_CREDENTIALS_HINT}"),
    }
}

/// Env keys, profiles (static keys, SSO, `credential_process`, assumed roles,
/// `aws login`), web identity, container and instance credentials. The chain
/// is built per lookup, so its profile files are read fresh.
async fn lookup_credentials(region: Region) -> Result<Credentials, CredentialsError> {
    let lookup = async {
        let chain = DefaultCredentialsChain::builder()
            .region(region)
            .build()
            .await;
        chain.provide_credentials().await
    };
    timeout(LOOKUP_TIMEOUT, lookup)
        .await
        .unwrap_or_else(|_| Err(CredentialsError::provider_timed_out(LOOKUP_TIMEOUT)))
}

fn invoke_request(client: &Client, url: &str) -> Result<Request, AgentError> {
    let request = client.post(url).header(CONTENT_TYPE, JSON).build()?;
    Ok(request)
}

fn set_header(request: &mut Request, name: &str, value: &str) -> Result<(), AgentError> {
    let name = HeaderName::try_from(name).map_err(signing_error)?;
    let value = HeaderValue::try_from(value).map_err(signing_error)?;
    request.headers_mut().insert(name, value);
    Ok(())
}

/// Signs the method, URL and headers `request` already holds, so the signature
/// covers what goes out. `content-type` ends up signed next to `host` and the
/// date, `user-agent` is left out because proxies rewrite it.
fn sign_request(
    request: &mut Request,
    credentials: Credentials,
    region: &Region,
    body: &[u8],
    time: SystemTime,
) -> Result<(), AgentError> {
    let identity = credentials.into();
    let params = v4::SigningParams::builder()
        .identity(&identity)
        .region(region.as_ref())
        .name(SIGNING_NAME)
        .time(time)
        .settings(SigningSettings::default())
        .build()
        .map_err(signing_error)?
        .into();
    let signable = SignableRequest::new(
        request.method().as_str(),
        request.url().as_str(),
        header_pairs(request.headers()),
        SignableBody::Bytes(body),
    )
    .map_err(signing_error)?;
    let (instructions, _) = sigv4::sign(signable, &params)
        .map_err(signing_error)?
        .into_parts();
    instructions
        .headers()
        .try_for_each(|(name, value)| set_header(request, name, value))
}

fn signing_error(e: impl Display) -> AgentError {
    AgentError::Config {
        message: format!("signing the Bedrock request: {e}"),
    }
}

/// The SDK's errors keep the useful part (an expired SSO session, a missing
/// profile) in their sources.
fn error_chain(error: &(dyn Error + 'static)) -> String {
    iter::successors(Some(error), |&e| e.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

fn decode_eventstream_frame(buf: &[u8]) -> Result<(usize, Option<Vec<u8>>), AgentError> {
    if buf.len() < MIN_EVENTSTREAM_FRAME {
        return Err(io_error(
            std::io::ErrorKind::UnexpectedEof,
            "eventstream frame too short",
        ));
    }

    let total_len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let headers_len = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;

    let malformed = |what: &'static str| io_error(std::io::ErrorKind::InvalidData, what);
    if total_len < MIN_EVENTSTREAM_FRAME {
        return Err(malformed("eventstream frame shorter than its prelude"));
    }
    if buf.len() < total_len {
        return Err(io_error(
            std::io::ErrorKind::UnexpectedEof,
            "incomplete eventstream frame",
        ));
    }

    let payload_end = total_len - MESSAGE_CRC_SIZE;
    let headers_end = PRELUDE_SIZE
        .checked_add(headers_len)
        .filter(|end| *end <= payload_end)
        .ok_or_else(|| malformed("eventstream headers run past the frame"))?;

    let headers_bytes = &buf[PRELUDE_SIZE..headers_end];
    let payload_bytes = &buf[headers_end..payload_end];

    let mut event_type = None;
    let mut exception_type = None;
    let mut pos = 0;

    while let Some((name, value)) = next_header(headers_bytes, &mut pos) {
        match (name, value) {
            (":event-type", Some(value)) => event_type = Some(value.to_string()),
            (":exception-type", Some(value)) => exception_type = Some(value.to_string()),
            _ => {}
        }
    }

    if let Some(exc) = exception_type {
        let message = std::str::from_utf8(payload_bytes)
            .unwrap_or("unknown error")
            .to_string();
        let status = match exc.as_str() {
            "ThrottlingException" => 429,
            "ValidationException" => 400,
            _ => 500,
        };
        return Err(AgentError::api(status, message));
    }

    let payload = if event_type.as_deref() == Some("chunk") && !payload_bytes.is_empty() {
        Some(payload_bytes.to_vec())
    } else {
        None
    };

    Ok((total_len, payload))
}

/// One header off the front of an encoded header block: its name and, for a string header,
/// its value. Advances `pos` past the whole header, whatever its type, and answers `None`
/// where the block ends or a length runs past it.
fn next_header<'a>(headers: &'a [u8], pos: &mut usize) -> Option<(&'a str, Option<&'a str>)> {
    let name_len = usize::from(*headers.get(*pos)?);
    *pos += 1;
    let name = std::str::from_utf8(headers.get(*pos..*pos + name_len)?).ok()?;
    *pos += name_len;
    let kind = *headers.get(*pos)?;
    *pos += 1;

    let value_len = match *HEADER_VALUE_WIDTHS.get(usize::from(kind))? {
        Some(width) => usize::from(width),
        None => {
            let width = headers.get(*pos..*pos + 2)?;
            *pos += 2;
            usize::from(u16::from_be_bytes([width[0], width[1]]))
        }
    };
    let value = headers.get(*pos..*pos + value_len)?;
    *pos += value_len;

    let value =
        (kind == STRING_HEADER_TYPE).then(|| std::str::from_utf8(value).unwrap_or_default());
    Some((name, value))
}

pub(crate) struct Bedrock {
    client: Client,
    stream_client: Client,
    auth: Auth,
    base_url: Option<String>,
    top_p: Option<f64>,
    stream_timeout: Duration,
    /// Resolved on the first request, so building the provider reads nothing.
    region: OnceCell<Region>,
}

impl Bedrock {
    pub fn new(timeouts: super::super::Timeouts) -> Self {
        Self {
            client: super::super::http_client(timeouts),
            stream_client: super::super::http_client_streaming(timeouts),
            auth: auth_from_env(),
            base_url: env::var(BASE_URL_ENV).ok(),
            top_p: resolve_bedrock_top_p(),
            stream_timeout: timeouts.stream,
            region: OnceCell::new(),
        }
    }

    async fn authorize(
        &self,
        request: &mut Request,
        body: &[u8],
        region: &Region,
    ) -> Result<(), AgentError> {
        match &self.auth {
            Auth::ApiKey(key) => set_header(
                request,
                super::super::AUTHORIZATION_HEADER,
                &super::super::bearer_value(key),
            ),
            Auth::Gateway => Ok(()),
            Auth::SigV4(cache) => {
                let now = SystemTime::now();
                let credentials = cache
                    .get(now, || lookup_credentials(region.clone()))
                    .await?;
                sign_request(request, credentials, region, body, now)
            }
        }
    }

    /// Claude's system inference profiles, the ids Bedrock invokes. Base model
    /// ids are left out: newer Claude models only answer through a profile.
    async fn do_list_models(&self) -> Result<Vec<ModelInfo>, AgentError> {
        let region = self.region().await;
        let mut models = Vec::new();
        let mut next_token: Option<String> = None;
        loop {
            let mut url = format!(
                "https://bedrock.{region}.amazonaws.com{INFERENCE_PROFILES_PATH}?typeEquals={SYSTEM_DEFINED_PROFILES}"
            );
            if let Some(token) = &next_token {
                url.push_str("&nextToken=");
                url.push_str(&super::super::urlenc(token));
            }
            let mut request = self.client.get(&url).build()?;
            self.authorize(&mut request, &[], region).await?;
            let body = super::super::ok_text(&self.client, request).await?;
            let page: InferenceProfilesPage = serde_json::from_str(&body)?;
            models.extend(claude_profiles(&page));
            match page.next_token {
                Some(token) if next_token.as_ref() != Some(&token) => next_token = Some(token),
                _ => break,
            }
        }
        models.sort_by(|a, b| a.id.cmp(&b.id));
        models.dedup_by(|a, b| a.id == b.id);
        Ok(models)
    }

    /// The next request asks the credential chain again, which picks up a new
    /// `aws sso login` or rotated keys. The region stays until a restart.
    async fn forget_credentials(&self) {
        if let Auth::SigV4(cache) = &self.auth {
            cache.forget().await;
        }
    }

    /// Claude Code's order: `AWS_REGION`, `AWS_DEFAULT_REGION`, the profile's
    /// region, then `us-east-1`.
    async fn region(&self) -> &Region {
        self.region
            .get_or_init(|| async {
                let chain =
                    RegionProviderChain::first_try(EnvironmentVariableRegionProvider::new())
                        .or_else(ProfileFileRegionProvider::new());
                let region = chain
                    .region()
                    .await
                    .unwrap_or_else(|| Region::from_static(DEFAULT_REGION));
                debug!(%region, "resolved Bedrock region");
                region
            })
            .await
    }
}

impl Provider for Bedrock {
    fn stream_message<'a>(
        &'a self,
        model: &'a Model,
        messages: &'a [Message],
        system: &'a str,
        tools: &'a Value,
        event_tx: &'a UnboundedSender<ProviderEvent>,
        opts: RequestOptions,
        _session_id: Option<&'a SessionRef>,
    ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
        Box::pin(async move {
            let region = self.region().await;
            let requested_id = env::var("ANTHROPIC_MODEL").unwrap_or_else(|_| model.id.clone());
            let long_context = model.id.ends_with(shared::LONG_CONTEXT_SUFFIX)
                || requested_id.ends_with(shared::LONG_CONTEXT_SUFFIX);
            let model_id = shared::strip_long_context(&requested_id).to_string();

            let mut body = shared::build_request_body_with_system(
                model,
                messages,
                &[shared::SystemBlock {
                    r#type: "text",
                    text: system,
                    cache_control: Some(shared::EPHEMERAL),
                }],
                tools,
                opts.thinking,
                ThinkingDisplay::Summarized,
                self.top_p,
            );
            // Fast mode lives only on the direct API, so Bedrock skips `opts.fast`
            // and never sends the `speed` param.
            body["anthropic_version"] = json!(BEDROCK_API_VERSION);
            let has_examples = tools
                .as_array()
                .is_some_and(|arr| arr.iter().any(|t| t.get("input_examples").is_some()));
            let mut betas = Vec::new();
            if has_examples {
                betas.push(shared::BETA_TOOL_EXAMPLES_BEDROCK);
            }
            if shared::has_deferred_tools(tools) {
                betas.push(shared::BETA_DEFERRED_TOOLS_BEDROCK);
            }
            if long_context {
                betas.push(shared::LONG_CONTEXT_BETA);
            }
            if !betas.is_empty() {
                body["anthropic_beta"] = json!(betas);
            }

            let encoded_model = super::super::urlenc(&model_id);
            let url = match &self.base_url {
                Some(base) => format!("{base}/model/{encoded_model}/invoke-with-response-stream"),
                None => format!(
                    "https://bedrock-runtime.{region}.amazonaws.com/model/{encoded_model}/invoke-with-response-stream"
                ),
            };

            let json_body = serde_json::to_vec(&body)?;
            let mut request = invoke_request(&self.stream_client, &url)?;
            self.authorize(&mut request, &json_body, region).await?;
            *request.body_mut() = Some(json_body.into());

            debug!(model = %model_id, %region, "sending Bedrock request");

            let response =
                super::super::execute(&self.stream_client, request, Some(self.stream_timeout))
                    .await?;
            let status = response.status().as_u16();
            if status != 200 {
                // SigV4 rejections are 403s, which never reach `refresh_auth`.
                if status == FORBIDDEN {
                    self.forget_credentials().await;
                }
                return Err(AgentError::from_response(response).await);
            }

            let mut parser = shared::EventParser::new(ThinkingDisplay::Summarized);
            read_frames(
                super::super::body_chunks(response, self.stream_timeout),
                self.stream_timeout,
                &mut parser,
                event_tx,
            )
            .await?;
            Ok(parser.finish())
        })
    }

    fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
        Box::pin(self.do_list_models())
    }

    fn refresh_auth(&self) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async move {
            self.forget_credentials().await;
            Ok(())
        })
    }

    fn reload_auth(&self) -> BoxFuture<'_, Result<(), AgentError>> {
        self.refresh_auth()
    }

    fn prompt_cache_ttl(&self) -> Option<Duration> {
        Some(shared::EPHEMERAL_TTL)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InferenceProfilesPage {
    #[serde(default)]
    inference_profile_summaries: Vec<InferenceProfileSummary>,
    next_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InferenceProfileSummary {
    inference_profile_id: String,
}

fn claude_profiles(page: &InferenceProfilesPage) -> impl Iterator<Item = ModelInfo> + '_ {
    page.inference_profile_summaries
        .iter()
        .filter(|profile| profile.inference_profile_id.contains(CLAUDE_MODEL_MARKER))
        .flat_map(|profile| {
            let id = profile.inference_profile_id.clone();
            [
                ModelInfo {
                    id: format!("{id}{}", shared::LONG_CONTEXT_SUFFIX),
                    context_window: Some(shared::LONG_CONTEXT_WINDOW),
                    ..Default::default()
                },
                ModelInfo {
                    id,
                    context_window: Some(shared::BASE_CONTEXT_WINDOW),
                    ..Default::default()
                },
            ]
        })
}

fn decode_event_payload(payload: &[u8]) -> Result<(String, String), AgentError> {
    let json_str =
        std::str::from_utf8(payload).map_err(|e| io_error(std::io::ErrorKind::InvalidData, e))?;
    let outer: Value = serde_json::from_str(json_str)?;

    let (parsed, json) = if let Some(b64) = outer.get("bytes").and_then(|b| b.as_str()) {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| io_error(std::io::ErrorKind::InvalidData, e))?;
        let json =
            String::from_utf8(decoded).map_err(|e| io_error(std::io::ErrorKind::InvalidData, e))?;
        let parsed: Value = serde_json::from_str(&json)?;
        (parsed, json)
    } else {
        (outer, json_str.to_string())
    };

    let event_type = parsed
        .get("type")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .to_string();
    Ok((event_type, json))
}

/// The frames off the body, every chunk read under `stream_timeout` so a stalled stream
/// fails as a timeout instead of hanging the turn. Stops at `message_stop`.
async fn read_frames<S>(
    body: S,
    stream_timeout: Duration,
    parser: &mut shared::EventParser,
    event_tx: &UnboundedSender<ProviderEvent>,
) -> Result<(), AgentError>
where
    S: Stream<Item = Result<Bytes, AgentError>> + Send + 'static,
{
    let mut frame_buf = Vec::new();
    let mut body = Box::pin(super::super::bounded_chunks(body, stream_timeout));

    while let Some(chunk) = body.try_next().await? {
        frame_buf.extend_from_slice(&chunk);

        while frame_buf.len() >= MIN_EVENTSTREAM_FRAME {
            let peek_total =
                u32::from_be_bytes([frame_buf[0], frame_buf[1], frame_buf[2], frame_buf[3]])
                    as usize;
            if frame_buf.len() < peek_total {
                break;
            }

            let (consumed, payload) = decode_eventstream_frame(&frame_buf)?;
            frame_buf.drain(..consumed);

            let Some(payload) = payload else {
                continue;
            };

            let (event_type, json) = decode_event_payload(&payload)?;

            if let ControlFlow::Break(()) = parser.process(&event_type, &json, event_tx)? {
                return Ok(());
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::future::{Ready, ready};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::UNIX_EPOCH;
    use tokio::sync::mpsc::unbounded_channel;

    use reqwest::header::HeaderMap;

    use super::*;
    use crate::{ContentBlock, ProviderEvent};
    use futures::stream;
    use std::io::ErrorKind;
    use test_case::test_case;

    const ACCESS_KEY: &str = "AKID";
    const OTHER_ACCESS_KEY: &str = "AKID2";
    const SECRET_KEY: &str = "SECRET";
    const API_KEY: &str = "bedrock-api-key";
    const REGION: &str = "us-east-1";
    const CHAIN_FAILED: &str = "sso endpoint unreachable";
    /// 2024-01-01T00:00:00Z, when the signature below was pinned.
    const SIGNED_AT: Duration = Duration::from_secs(1_704_067_200);
    const EVENT_TYPE_HEADER: &str = ":event-type";
    const CHUNK_EVENT: &str = "chunk";
    const DATE_HEADER: &str = ":date";
    const DATE_HEADER_VALUE: i64 = 1_704_067_200;
    const TIMESTAMP_HEADER_KIND: u8 = 8;
    const HEADERS_LEN_PAST_FRAME: u32 = 13;
    const LONG_ENOUGH_FRAME: u32 = 64;
    const STREAM_TIMEOUT: Duration = Duration::from_millis(50);

    fn credentials(access_key: &str, expiry: Option<SystemTime>) -> Credentials {
        Credentials::new(access_key, SECRET_KEY, None, expiry, "test")
    }

    fn signed_headers(url: &str, session_token: Option<&str>) -> HeaderMap {
        let credentials = Credentials::new(
            ACCESS_KEY,
            SECRET_KEY,
            session_token.map(String::from),
            None,
            "test",
        );
        let mut request = invoke_request(&Client::new(), url).unwrap();
        sign_request(
            &mut request,
            credentials,
            &Region::from_static(REGION),
            b"{}",
            UNIX_EPOCH + SIGNED_AT,
        )
        .unwrap();
        request.headers().clone()
    }

    #[test]
    fn sigv4_signing_encodes_path_segments() {
        // The URL below has '%3A' from a real Bedrock model ID. The pinned signature
        // was computed against the doubly encoded '%253A' canonical path, so this
        // test fails the moment someone stops re-encoding the path.
        let url = "https://bedrock-runtime.us-east-1.amazonaws.com/model/anthropic.claude-3-5-sonnet-20241022-v2%3A0/invoke-with-response-stream";
        let headers = signed_headers(url, None);
        let auth = headers[super::super::super::AUTHORIZATION_HEADER]
            .to_str()
            .unwrap();
        assert!(
            auth.contains(
                "Signature=ff69b69725fa6fa2de10b57605b9fca403f357980e082d138d1772abe10fbea2"
            ),
            "unexpected signature: {auth}"
        );
    }

    #[test_case(None ; "without_session_token")]
    #[test_case(Some("TOKEN") ; "with_session_token")]
    fn sigv4_signing(session_token: Option<&str>) {
        let headers = signed_headers(
            "https://bedrock-runtime.us-east-1.amazonaws.com/model/test/invoke",
            session_token,
        );
        let auth = headers[super::super::super::AUTHORIZATION_HEADER]
            .to_str()
            .unwrap();
        assert!(auth.starts_with(
            "AWS4-HMAC-SHA256 Credential=AKID/20240101/us-east-1/bedrock/aws4_request"
        ));
        let expected_signed = if session_token.is_some() {
            "SignedHeaders=content-type;host;x-amz-date;x-amz-security-token"
        } else {
            "SignedHeaders=content-type;host;x-amz-date"
        };
        assert!(
            auth.contains(expected_signed),
            "Authorization missing expected SignedHeaders: {auth}"
        );
        assert_eq!(
            headers
                .get("x-amz-security-token")
                .map(|v| v.to_str().unwrap()),
            session_token
        );
    }

    #[test_case(Some(API_KEY), true, "api key" ; "key_beats_gateway")]
    #[test_case(Some(""), false, "sigv4" ; "empty_key_is_unset")]
    #[test_case(None, true, "gateway" ; "gateway")]
    #[test_case(None, false, "sigv4" ; "credential_chain")]
    fn auth_order(env_key: Option<&str>, skip_auth: bool, expected: &str) {
        assert_eq!(
            choose_auth(env_key.map(String::from), skip_auth).name(),
            expected
        );
    }

    #[test_case(None, None ; "static_credentials_never_refresh")]
    #[test_case(Some(3600), Some(3300) ; "five_minutes_early")]
    #[test_case(Some(240), Some(120) ; "short_lived_halfway")]
    fn refresh_at_cases(expires_in: Option<u64>, refresh_in: Option<u64>) {
        let now = SystemTime::now();
        let expiry = expires_in.map(|secs| now + Duration::from_secs(secs));
        assert_eq!(
            refresh_at(&credentials(ACCESS_KEY, expiry), now),
            refresh_in.map(|secs| now + Duration::from_secs(secs))
        );
    }

    fn answer(
        calls: &AtomicUsize,
        result: Result<Credentials, CredentialsError>,
    ) -> impl FnOnce() -> Ready<Result<Credentials, CredentialsError>> + '_ {
        move || {
            calls.fetch_add(1, Ordering::Relaxed);
            ready(result)
        }
    }

    fn access_key(result: Result<Credentials, AgentError>) -> String {
        result.unwrap().access_key_id().to_owned()
    }

    #[tokio::test]
    async fn cache_reuses_fresh_credentials() {
        let (cache, calls, now) = (
            CredentialCache::default(),
            AtomicUsize::new(0),
            SystemTime::now(),
        );
        for _ in 0..2 {
            let found = cache
                .get(now, answer(&calls, Ok(credentials(ACCESS_KEY, None))))
                .await;
            assert_eq!(access_key(found), ACCESS_KEY);
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn cache_refreshes_inside_the_margin() {
        let (cache, calls, now) = (
            CredentialCache::default(),
            AtomicUsize::new(0),
            SystemTime::now(),
        );
        let expiry = Some(now + Duration::from_secs(600));
        cache
            .get(now, answer(&calls, Ok(credentials(ACCESS_KEY, expiry))))
            .await
            .unwrap();
        let later = now + Duration::from_secs(420);
        let found = cache
            .get(
                later,
                answer(&calls, Ok(credentials(OTHER_ACCESS_KEY, None))),
            )
            .await;
        assert_eq!(access_key(found), OTHER_ACCESS_KEY);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn failed_refresh_keeps_credentials_that_still_work() {
        let (cache, calls, now) = (
            CredentialCache::default(),
            AtomicUsize::new(0),
            SystemTime::now(),
        );
        let expiry = Some(now + Duration::from_secs(600));
        cache
            .get(now, answer(&calls, Ok(credentials(ACCESS_KEY, expiry))))
            .await
            .unwrap();
        let later = now + Duration::from_secs(420);
        let failed = Err(CredentialsError::provider_error(CHAIN_FAILED));
        let found = cache.get(later, answer(&calls, failed)).await;
        assert_eq!(access_key(found), ACCESS_KEY);
    }

    #[tokio::test]
    async fn missing_credentials_are_remembered_until_forgotten() {
        let (cache, calls, now) = (
            CredentialCache::default(),
            AtomicUsize::new(0),
            SystemTime::now(),
        );
        for _ in 0..2 {
            let missing = Err(CredentialsError::not_loaded_no_source());
            assert!(cache.get(now, answer(&calls, missing)).await.is_err());
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        cache.forget().await;
        let found = cache
            .get(now, answer(&calls, Ok(credentials(ACCESS_KEY, None))))
            .await;
        assert_eq!(access_key(found), ACCESS_KEY);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn transient_failures_are_not_remembered() {
        let (cache, calls, now) = (
            CredentialCache::default(),
            AtomicUsize::new(0),
            SystemTime::now(),
        );
        let failed = Err(CredentialsError::provider_error(CHAIN_FAILED));
        let error = cache.get(now, answer(&calls, failed)).await.unwrap_err();
        assert!(error.to_string().contains(CHAIN_FAILED), "{error}");
        let found = cache
            .get(now, answer(&calls, Ok(credentials(ACCESS_KEY, None))))
            .await;
        assert_eq!(access_key(found), ACCESS_KEY);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    fn push_string_header(headers: &mut Vec<u8>, name: &str, value: &str) {
        headers.push(name.len() as u8);
        headers.extend_from_slice(name.as_bytes());
        headers.push(STRING_HEADER_TYPE);
        headers.extend_from_slice(&(value.len() as u16).to_be_bytes());
        headers.extend_from_slice(value.as_bytes());
    }

    fn push_timestamp_header(headers: &mut Vec<u8>, name: &str, value: i64) {
        headers.push(name.len() as u8);
        headers.extend_from_slice(name.as_bytes());
        headers.push(TIMESTAMP_HEADER_KIND);
        headers.extend_from_slice(&value.to_be_bytes());
    }

    fn wrap_frame(header_buf: &[u8], payload: &[u8]) -> Vec<u8> {
        let headers_len = header_buf.len() as u32;
        let total_len = PRELUDE_SIZE as u32 + headers_len + payload.len() as u32 + 4;

        let mut frame = Vec::new();
        frame.extend_from_slice(&total_len.to_be_bytes());
        frame.extend_from_slice(&headers_len.to_be_bytes());
        frame.extend_from_slice(&0u32.to_be_bytes());
        frame.extend_from_slice(header_buf);
        frame.extend_from_slice(payload);
        frame.extend_from_slice(&0u32.to_be_bytes());
        frame
    }

    fn build_eventstream_frame(header_name: &str, header_value: &str, payload: &[u8]) -> Vec<u8> {
        let mut header_buf = Vec::new();
        push_string_header(&mut header_buf, header_name, header_value);
        wrap_frame(&header_buf, payload)
    }

    #[test]
    fn decode_eventstream_chunk_returns_payload() {
        let payload = b"{\"type\":\"content_block_delta\"}";
        let frame = build_eventstream_frame(":event-type", "chunk", payload);
        let (consumed, data) = decode_eventstream_frame(&frame).unwrap();
        assert_eq!(consumed, frame.len());
        assert_eq!(data.unwrap(), payload);
    }

    #[test]
    fn decode_eventstream_metadata_returns_none() {
        let frame = build_eventstream_frame(":event-type", "initial-response", b"");
        let (consumed, data) = decode_eventstream_frame(&frame).unwrap();
        assert_eq!(consumed, frame.len());
        assert!(data.is_none());
    }

    /// A prelude can claim any lengths it likes; the slices must be checked against what the
    /// buffer actually holds instead of panicking on the subtraction.
    #[test_case(PRELUDE_SIZE as u32, 0 ; "total_len_below_the_prelude")]
    #[test_case(MIN_EVENTSTREAM_FRAME as u32, HEADERS_LEN_PAST_FRAME ; "headers_run_past_the_frame")]
    #[test_case(LONG_ENOUGH_FRAME, LONG_ENOUGH_FRAME ; "headers_len_past_total_len")]
    fn malformed_eventstream_lengths_are_invalid_data(total_len: u32, headers_len: u32) {
        let mut frame = vec![0u8; LONG_ENOUGH_FRAME as usize];
        frame[..4].copy_from_slice(&total_len.to_be_bytes());
        frame[4..8].copy_from_slice(&headers_len.to_be_bytes());

        let error = decode_eventstream_frame(&frame).unwrap_err();
        assert!(
            matches!(error, AgentError::Io(ref e) if e.kind() == ErrorKind::InvalidData),
            "{error}"
        );
    }

    #[test]
    fn an_empty_eventstream_buffer_is_unexpected_eof() {
        let error = decode_eventstream_frame(&[]).unwrap_err();
        assert!(
            matches!(error, AgentError::Io(ref e) if e.kind() == ErrorKind::UnexpectedEof),
            "{error}"
        );
    }

    /// The header loop stops at the first header it cannot read as a string, which would hide
    /// the `:event-type` behind a bool, a number or a timestamp.
    #[test]
    fn a_non_string_header_does_not_hide_the_event_type() {
        let payload = b"{\"type\":\"content_block_delta\"}";
        let mut headers = Vec::new();
        push_timestamp_header(&mut headers, DATE_HEADER, DATE_HEADER_VALUE);
        push_string_header(&mut headers, EVENT_TYPE_HEADER, CHUNK_EVENT);

        let frame = wrap_frame(&headers, payload);
        let (consumed, data) = decode_eventstream_frame(&frame).unwrap();
        assert_eq!(consumed, frame.len());
        assert_eq!(data.unwrap(), payload);
    }

    /// `response.chunk()` had no deadline, so a stream that stopped after its headers hung the
    /// turn until the socket died.
    #[tokio::test]
    async fn a_stalled_body_stream_is_a_timeout() {
        let (tx, _rx) = unbounded_channel();
        let mut parser = shared::EventParser::new(ThinkingDisplay::Summarized);
        let stalled = stream::pending::<Result<Bytes, AgentError>>();

        let error = read_frames(stalled, STREAM_TIMEOUT, &mut parser, &tx)
            .await
            .unwrap_err();
        assert!(matches!(error, AgentError::Timeout { .. }), "{error}");
    }

    #[test_case("ValidationException", 400, "Access denied" ; "validation_exception")]
    #[test_case("ThrottlingException", 429, "Rate exceeded" ; "throttling_exception")]
    #[test_case("UnknownException", 500, "oops" ; "unknown_maps_to_500")]
    fn decode_eventstream_exception(exc_type: &str, expected_status: u16, msg: &str) {
        let frame = build_eventstream_frame(":exception-type", exc_type, msg.as_bytes());
        let err = decode_eventstream_frame(&frame).unwrap_err();
        match err {
            AgentError::Api {
                status, message, ..
            } => {
                assert_eq!(status, expected_status);
                assert_eq!(message, msg);
            }
            other => panic!("expected Api error, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn event_parser_text_stream() {
        let (tx, mut rx) = unbounded_channel();
        let mut parser = shared::EventParser::new(ThinkingDisplay::Summarized);

        let steps: &[(&str, &str)] = &[
            (
                "message_start",
                r#"{"type":"message_start","message":{"usage":{"input_tokens":10}}}"#,
            ),
            (
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}"#,
            ),
        ];
        for (event, data) in steps {
            assert!(parser.process(event, data, &tx).unwrap().is_continue());
        }
        assert!(
            parser
                .process("message_stop", r#"{"type":"message_stop"}"#, &tx)
                .unwrap()
                .is_break()
        );

        let resp = parser.finish();
        assert_eq!(resp.usage.input, 10);
        assert!(matches!(&resp.message.content[0], ContentBlock::Text { text } if text == "Hello"));
        assert!(
            iter::from_fn(|| rx.try_recv().ok())
                .any(|e| matches!(e, ProviderEvent::TextDelta { text } if text == "Hello"))
        );
    }
    #[test_case(
        r#"{"inferenceProfileSummaries":[{"inferenceProfileId":"us.anthropic.claude-sonnet-4-5-20250929-v1:0"},{"inferenceProfileId":"us.meta.llama3-1-70b-instruct-v1:0"},{"inferenceProfileId":"eu.anthropic.claude-haiku-4-5-20251001-v1:0"}]}"#,
        &[
            "us.anthropic.claude-sonnet-4-5-20250929-v1:0-1m",
            "us.anthropic.claude-sonnet-4-5-20250929-v1:0",
            "eu.anthropic.claude-haiku-4-5-20251001-v1:0-1m",
            "eu.anthropic.claude-haiku-4-5-20251001-v1:0",
        ]
        ; "keeps_only_claude_profiles_with_long_context_variants"
    )]
    #[test_case(r#"{"inferenceProfileSummaries":[]}"#, &[] ; "empty_page")]
    fn claude_profiles_are_filtered_from_the_listing(page: &str, expected: &[&str]) {
        let page: InferenceProfilesPage = serde_json::from_str(page).unwrap();
        let ids: Vec<String> = claude_profiles(&page).map(|m| m.id).collect();
        assert_eq!(ids, expected);
    }

    #[test]
    fn base_claude_profile_stays_at_base_window() {
        let page: InferenceProfilesPage = serde_json::from_str(
            r#"{"inferenceProfileSummaries":[{"inferenceProfileId":"us.anthropic.claude-sonnet-4-5-20250929-v1:0"}]}"#,
        )
        .unwrap();
        let base = claude_profiles(&page)
            .find(|m| !m.id.ends_with(shared::LONG_CONTEXT_SUFFIX))
            .unwrap();
        assert_eq!(base.context_window, Some(shared::BASE_CONTEXT_WINDOW));
    }

    #[test]
    fn inference_profiles_page_reads_the_pagination_token() {
        let page: InferenceProfilesPage =
            serde_json::from_str(r#"{"inferenceProfileSummaries":[],"nextToken":"NEXT"}"#).unwrap();
        assert_eq!(page.next_token.as_deref(), Some("NEXT"));
    }
}
