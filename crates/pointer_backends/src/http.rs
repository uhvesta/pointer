//! What every HTTP backend shares: sending a request, reading the reply as it streams in, and
//! giving up on it as soon as the prediction is cancelled.

use std::io::{BufRead, BufReader, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use pointer_core::{BackendCompletion, CompiledPrompt, PromptFormat};
use serde_json::Value;
use ureq::tls::{RootCerts, TlsConfig};

/// An error reply can be a whole HTML page.
const MAX_ERROR_CHARS: usize = 300;

pub(crate) struct Http {
    agent: ureq::Agent,
    timeout: Duration,
}

/// Writing a whole file takes longer than a line, so allow this much more for it.
const MORE_FOR_LONG_REPLIES: u32 = 4;
const LONG_REPLY_TOKENS: u32 = 1_000;

impl Http {
    pub(crate) fn new(timeout_ms: u64) -> Self {
        let timeout = Duration::from_millis(timeout_ms.max(500));
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            // Read the reply ourselves, because it says what was wrong with the request.
            .http_status_as_error(false)
            // Trust what the computer trusts. Many company networks have a certificate of their own.
            .tls_config(TlsConfig::builder().root_certs(RootCerts::PlatformVerifier).build())
            .build()
            .into();
        Self { agent, timeout }
    }

    /// GET one JSON object.
    pub(crate) fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<Value> {
        let mut request = self.agent.get(url);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut response = request.call().with_context(|| format!("request to {url} failed"))?;
        refuse_errors(url, &mut response)?;
        response.body_mut().read_json().with_context(|| format!("{url} did not answer with JSON"))
    }

    /// POST `body` and collect the text of the reply, whether it streams or comes as one object.
    /// `read` is called for each JSON message, and says whether to go on.
    pub(crate) fn text(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: &Value,
        most_tokens: u32,
        cancel: Option<&AtomicBool>,
        read: impl Fn(&Value, &mut Reply) -> bool,
    ) -> Result<Reply> {
        let timeout = if most_tokens > LONG_REPLY_TOKENS { self.timeout * MORE_FOR_LONG_REPLIES } else { self.timeout };
        let mut request = self.agent.post(url).config().timeout_global(Some(timeout)).build();
        request = request.header("Content-Type", "application/json");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut response = request.send_json(body).with_context(|| format!("request to {url} failed"))?;
        refuse_errors(url, &mut response)?;
        let mut reply = Reply::default();
        read_messages(response.into_body().into_reader(), cancel, |message| read(message, &mut reply))?;
        Ok(reply)
    }
}

fn refuse_errors(url: &str, response: &mut ureq::http::Response<ureq::Body>) -> Result<()> {
    let status = response.status().as_u16();
    if status >= 400 {
        let detail = response.body_mut().read_to_string().unwrap_or_default();
        let detail: String = detail.split_whitespace().collect::<Vec<_>>().join(" ");
        bail!("{url} answered {status}: {}", detail.chars().take(MAX_ERROR_CHARS).collect::<String>());
    }
    Ok(())
}

#[derive(Debug, Default)]
pub(crate) struct Reply {
    pub(crate) text: String,
    pub(crate) truncated: bool,
}

impl Reply {
    pub(crate) fn push(&mut self, text: &Value) {
        self.text.push_str(text.as_str().unwrap_or_default());
    }

    /// Cut the text at the first of `stops`, for servers and models that don't do it themselves.
    pub(crate) fn hit_stop(&mut self, stops: &[String]) -> bool {
        let Some(at) = stops.iter().filter(|s| !s.is_empty()).filter_map(|s| self.text.find(s.as_str())).min()
        else {
            return false;
        };
        self.text.truncate(at);
        true
    }

    pub(crate) fn into_completion(self, backend: &str, started: std::time::Instant) -> BackendCompletion {
        BackendCompletion {
            truncated: self.truncated,
            ..BackendCompletion::new(self.text, backend, started.elapsed().as_millis() as u64)
        }
    }
}

/// Server-sent events, one JSON object per line, or a single JSON object over any number of lines.
fn read_messages(
    reader: impl Read,
    cancel: Option<&AtomicBool>,
    mut each: impl FnMut(&Value) -> bool,
) -> Result<()> {
    let mut other = String::new();
    let mut seen = false;
    for line in BufReader::new(reader).lines() {
        if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            bail!("prediction cancelled");
        }
        let line = line.context("the reply broke off")?;
        let data = line.strip_prefix("data:").unwrap_or(&line).trim();
        if data == "[DONE]" {
            return Ok(());
        }
        match serde_json::from_str::<Value>(data) {
            Ok(message) if message.is_object() => {
                if let Some(error) = message.get("error").filter(|e| !e.is_null()) {
                    bail!("the model server reported an error: {error}");
                }
                seen = true;
                if !each(&message) {
                    return Ok(());
                }
            }
            _ => {
                other.push_str(&line);
                other.push('\n');
            }
        }
    }
    if !seen {
        let message = serde_json::from_str(&other).context("the reply is not JSON")?;
        each(&message);
    }
    Ok(())
}

/// The key to send to `url`. An error if one is configured and missing, unless the server is on this
/// computer, where a key is rarely needed.
pub(crate) fn api_key(url: &str, inline: Option<&str>, env: Option<&str>) -> Result<Option<String>> {
    let key = inline
        .map(str::to_owned)
        .or_else(|| env.and_then(|name| std::env::var(name).ok()))
        .filter(|key| !key.is_empty());
    match env {
        Some(name) if key.is_none() && !is_local(url) => bail!("no API key: `{name}` is not set"),
        _ => Ok(key),
    }
}

pub(crate) fn is_local(url: &str) -> bool {
    ["//127.", "//localhost", "//[::1]", "//0.0.0.0"].iter().any(|host| url.contains(host))
}

pub(crate) fn join_url(base: &str, path: &str) -> String {
    format!("{}/{path}", base.trim_end_matches('/'))
}

pub(crate) fn require_chat_format(backend: &str, prompt: &CompiledPrompt) -> Result<()> {
    if matches!(prompt.format, PromptFormat::Fim | PromptFormat::Zeta2_1) {
        bail!(
            "backend `{backend}` only chats, so prompt_format can't be fim or zeta2_1; use edit_span, \
             or an open_ai_compat or ollama backend"
        );
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod testing {
    //! A server that answers each request with the next canned reply and keeps what it was sent.

    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::{Receiver, channel};

    use serde_json::Value;

    pub(crate) struct Sent {
        pub(crate) path: String,
        pub(crate) headers: String,
        pub(crate) body: Value,
    }

    pub(crate) fn serve(replies: Vec<(u16, String)>) -> (String, Receiver<Sent>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for (status, reply) in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") && headers != "\r\n" {
                    reader.read_line(&mut headers).unwrap();
                }
                let headers = headers.to_lowercase();
                let length = headers
                    .lines()
                    .find_map(|h| h.strip_prefix("content-length:"))
                    .map_or(0, |v| v.trim().parse().unwrap());
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let path = first.split(' ').nth(1).unwrap().to_owned();
                let _ = tx.send(Sent { path, headers, body: serde_json::from_slice(&body).unwrap_or_default() });
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
        });
        (url, rx)
    }

    pub(crate) fn sse(events: &[Value]) -> String {
        events.iter().map(|e| format!("data: {e}\n\n")).collect()
    }
}
