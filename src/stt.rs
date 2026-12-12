use std::cell::Cell;
use std::io::{self, Read};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;

use crate::config;
use crate::logging;

fn endpoints(base: &str) -> (String, String) {
    let base = base.trim_end_matches('/');
    (
        format!("{base}/chat/completions"),
        format!("{base}/audio/transcriptions"),
    )
}

/// True when the configured model routes through the audio transcriptions
/// endpoint (file-style upload) rather than chat/completions. Covers the
/// file-model families (whisper, voxtral, scribe), OpenAI's *-transcribe
/// models and ASR-named models (e.g. qwen3-asr).
pub fn uses_transcriptions_endpoint(model: &str) -> bool {
    let m = model.to_lowercase();
    ["whisper", "voxtral", "transcribe", "scribe", "asr"]
        .iter()
        .any(|k| m.contains(k))
}

/// A successful transcription; `fell_back_to` is `Some(model)` when the
/// configured fallback model produced the text instead of the primary.
pub struct Transcript {
    pub text: String,
    pub fell_back_to: Option<String>,
}

/// Without an answer this long, a second request is sent in parallel, then a
/// third after the next delay. Speech hosts stall in bursts: a fresh request
/// (to the fallback model, or to the primary on another of its hosts) is
/// answered long before the stalled one gives up.
const HEDGE_AT: [Duration; 2] = [Duration::from_secs(8), Duration::from_secs(16)];
/// Overall budget for every attempt. OpenRouter waits about 60 s for a
/// speech model's host before giving up itself, so a slow-but-working answer
/// is never cut off first.
const DEADLINE: Duration = Duration::from_secs(62);
/// In-flight attempts share the deadline; this is how long they then get to
/// report how they ended.
const GRACE: Duration = Duration::from_secs(1);
/// Establishing the connection should take well under a second on any
/// working route; 8 s catches a black-holed route long before the OS default.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);

/// Transcribe a 16 kHz mono WAV (`audio::Take::to_wav`) through any
/// OpenAI-compatible provider.
pub fn transcribe_wav(wav: &[u8]) -> Result<Transcript, String> {
    let cfg = config::load();
    if cfg.api_key.trim().is_empty() {
        // The "no-key:" marker lets the tray show the dedicated "API key
        // missing" balloon regardless of UI language.
        return Err(format!("no-key: {}", crate::ui::t().err_no_key));
    }
    // Attempt 2 asks the fallback when one is configured — another model
    // usually sits on another host — and attempt 3 re-asks the primary: a
    // new request to OpenRouter is load-balanced across the model's hosts.
    let fallback = fallback_config(&cfg);
    let attempts: Vec<config::Config> = (0..=HEDGE_AT.len())
        .map(|i| match i {
            1 => fallback.clone().unwrap_or_else(|| cfg.clone()),
            _ => cfg.clone(),
        })
        .collect();
    let wav: Arc<[u8]> = Arc::from(wav);
    let started = Instant::now();
    let outcome = race(&HEDGE_AT, DEADLINE, GRACE, |i, deadline, tx| {
        spawn_attempt(
            &attempts[i],
            Arc::clone(&wav),
            i,
            attempts.len(),
            deadline,
            tx,
        )
    });
    let (won, text) = match outcome {
        Ok(winner) => winner,
        Err(failures) => {
            let each: Vec<String> = failures
                .iter()
                .map(|(i, f)| format!("#{} {}", i + 1, f.kind))
                .collect();
            logging::log(&format!(
                "transcribe failed after {:.2}s: {}",
                started.elapsed().as_secs_f32(),
                each.join(", ")
            ));
            let failed = final_failure(&failures);
            let cfg = &attempts[failed.0];
            return Err(failure_message(
                crate::ui::t(),
                &failed.1,
                host_of(&cfg.api_base),
                &cfg.model,
            ));
        }
    };
    logging::log(&format!(
        "transcribe ok via attempt {} ({}) in {:.2}s",
        won + 1,
        attempts[won].model,
        started.elapsed().as_secs_f32()
    ));
    let text = if cfg.convert_to_traditional {
        crate::zh::s2t(&text)
    } else {
        text
    };
    Ok(Transcript {
        text,
        fell_back_to: if won == 1 {
            fallback.map(|fb| fb.model)
        } else {
            None
        },
    })
}

/// The fallback model's settings, or None when no fallback model is set. An
/// empty fallback endpoint/key means "same as the primary".
fn fallback_config(cfg: &config::Config) -> Option<config::Config> {
    let model = cfg.fallback_model.trim();
    if model.is_empty() {
        return None;
    }
    let mut fb = cfg.clone();
    fb.model = model.to_string();
    if !cfg.fallback_api_base.trim().is_empty() {
        fb.api_base = cfg.fallback_api_base.trim().to_string();
    }
    if !cfg.fallback_api_key.trim().is_empty() {
        fb.api_key = cfg.fallback_api_key.trim().to_string();
    }
    Some(fb)
}

/// What one attempt reports back: its index and its outcome.
type Report = (usize, Result<String, Failure>);
type Reporter = mpsc::Sender<Report>;

/// Run up to `hedges.len() + 1` attempts and return the first text. Attempt
/// 0 starts at once; attempt n starts once `hedges[n - 1]` has passed without
/// an answer, or immediately when an earlier attempt has failed. Every
/// attempt must give up at the deadline it is handed. When nothing produced
/// text, every attempt's failure is returned in attempt order.
fn race(
    hedges: &[Duration],
    deadline: Duration,
    grace: Duration,
    mut start: impl FnMut(usize, Instant, Reporter),
) -> Result<(usize, String), Vec<(usize, Failure)>> {
    let count = hedges.len() + 1;
    let (tx, rx) = mpsc::channel::<Report>();
    let started = Instant::now();
    let end = started + deadline;
    let mut launched = 0;
    let mut failed: Vec<(usize, Failure)> = Vec::new();
    let mut rush = false;
    loop {
        while launched < count
            && (launched == 0 || rush || Instant::now() >= started + hedges[launched - 1])
        {
            start(launched, end, tx.clone());
            launched += 1;
            rush = false;
        }
        if failed.len() == count {
            return Err(failed);
        }
        if launched == count && Instant::now() >= end {
            while failed.len() < launched {
                let left = (end + grace).saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                match rx.recv_timeout(left) {
                    Ok((i, Ok(text))) => return Ok((i, text)),
                    Ok((i, Err(f))) => failed.push((i, f)),
                    Err(_) => break,
                }
            }
            for i in 0..count {
                if !failed.iter().any(|(j, _)| *j == i) {
                    failed.push((
                        i,
                        Failure {
                            kind: Kind::NotSent,
                            detail: "no result before the deadline".into(),
                        },
                    ));
                }
            }
            failed.sort_by_key(|(i, _)| *i);
            return Err(failed);
        }
        let wake = started
            + if launched < count {
                hedges[launched - 1]
            } else {
                deadline
            };
        // `tx` is alive in this frame, so the receiver can never see a
        // disconnect; `.ok()` leaves only "nothing arrived in time".
        match rx
            .recv_timeout(wake.saturating_duration_since(Instant::now()))
            .ok()
        {
            Some((i, Ok(text))) => return Ok((i, text)),
            Some((i, Err(f))) => {
                failed.push((i, f));
                rush = true;
            }
            None => {}
        }
    }
}

fn spawn_attempt(
    cfg: &config::Config,
    wav: Arc<[u8]>,
    i: usize,
    of: usize,
    deadline: Instant,
    tx: Reporter,
) {
    let cfg = cfg.clone();
    std::thread::spawn(move || {
        let _ = tx.send((i, attempt(&cfg, &wav, i, of, deadline)));
    });
}

/// One request to one model. Logs its own phases and outcome; the audio is
/// sent with the settings in `cfg`, which may be the fallback's.
fn attempt(
    cfg: &config::Config,
    wav: &[u8],
    i: usize,
    of: usize,
    deadline: Instant,
) -> Result<String, Failure> {
    let started = Instant::now();
    let transcriptions = uses_transcriptions_endpoint(&cfg.model);
    let (chat_url, stt_url) = endpoints(&cfg.api_base);
    let url = if transcriptions { &stt_url } else { &chat_url };
    let host = host_of(url);
    let (body, content_type) = build_body(cfg, wav);
    let marks = Marks::default();
    let result = send(cfg, url, &body, &content_type, deadline, &marks)
        .and_then(|json| text_of(&json, transcriptions));
    let total = started.elapsed().as_secs_f32();
    let phases = match marks.first_read.get() {
        None => "never connected".to_string(),
        Some(first) => {
            let connect = (first - started).as_secs_f32();
            match marks.eof.get() {
                Some(eof) => {
                    let upload = (eof - first).as_secs_f32();
                    format!(
                        "connect {connect:.2}s, upload {upload:.2}s, wait {:.2}s",
                        total - connect - upload
                    )
                }
                None => format!("connect {connect:.2}s, upload unfinished"),
            }
        }
    };
    let head = format!(
        "attempt {}/{of} model={} {host}: audio {:.1}s, {} KB up",
        i + 1,
        cfg.model,
        crate::audio::wav_seconds(wav),
        body.len() / 1024
    );
    match &result {
        Ok(_) => logging::log(&format!("{head}: ok in {total:.2}s ({phases})")),
        Err(f) => logging::log(&format!(
            "{head}: {} after {total:.2}s ({phases}) [{}]",
            f.kind,
            truncate(&f.detail.replace(['\n', '\r'], " "), 300)
        )),
    }
    result
}

fn agent() -> Result<ureq::Agent, String> {
    Ok(ureq::AgentBuilder::new()
        .tls_connector(std::sync::Arc::new(
            native_tls::TlsConnector::new().map_err(|e| format!("TLS init failed: {e}"))?,
        ))
        .timeout_connect(CONNECT_TIMEOUT)
        .build())
}

/// Phase marks of one request, stamped by `Body` as ureq consumes it.
#[derive(Default)]
struct Marks {
    first_read: Cell<Option<Instant>>,
    eof: Cell<Option<Instant>>,
}

/// Request body that timestamps when ureq first reads it (TCP, TLS and the
/// request line are done) and when it has been handed over completely.
struct Body<'a> {
    bytes: &'a [u8],
    pos: usize,
    marks: &'a Marks,
}

impl Read for Body<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.marks.first_read.get().is_none() {
            self.marks.first_read.set(Some(Instant::now()));
        }
        let n = out.len().min(self.bytes.len() - self.pos);
        out[..n].copy_from_slice(&self.bytes[self.pos..self.pos + n]);
        self.pos += n;
        if self.pos == self.bytes.len() {
            self.marks.eof.set(Some(Instant::now()));
        }
        Ok(n)
    }
}

/// Send one request and parse its JSON answer.
fn send(
    cfg: &config::Config,
    url: &str,
    body: &[u8],
    content_type: &str,
    deadline: Instant,
    marks: &Marks,
) -> Result<serde_json::Value, Failure> {
    let agent = agent().map_err(|e| Failure {
        kind: Kind::NotSent,
        detail: e,
    })?;
    let mut payload = Body {
        bytes: body,
        pos: 0,
        marks,
    };
    let response = agent
        .post(url)
        .set("Authorization", &format!("Bearer {}", cfg.api_key.trim()))
        .set("X-Title", "BYOK-STT")
        .set("Content-Type", content_type)
        .set("Content-Length", &body.len().to_string())
        .timeout(deadline.saturating_duration_since(Instant::now()))
        .send(&mut payload)
        .map_err(|e| classify(e, marks))?;
    response.into_json().map_err(|e| Failure {
        kind: if e.kind() == io::ErrorKind::TimedOut {
            Kind::NoAnswer
        } else {
            Kind::BadResponse
        },
        detail: format!("unreadable response: {e}"),
    })
}

/// Why an attempt failed, and the detail worth logging.
#[derive(Debug, Clone)]
struct Failure {
    kind: Kind,
    detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// The server answered with an error status.
    Status(u16),
    /// The audio was sent and nothing came back in time (or the connection
    /// dropped while waiting).
    NoAnswer,
    /// The provider's name could not be resolved.
    Dns,
    /// Connect or TLS failed, or the upload itself stalled.
    NotSent,
    /// A 2xx answer that could not be read as a transcription.
    BadResponse,
}

impl Kind {
    /// Lower is more useful to show the user: what the server said beats "no
    /// answer", which beats "could not send".
    fn rank(self) -> u8 {
        match self {
            Kind::Status(_) => 0,
            Kind::NoAnswer => 1,
            Kind::Dns | Kind::NotSent => 2,
            Kind::BadResponse => 3,
        }
    }
}

impl std::fmt::Display for Kind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Kind::Status(code) => write!(f, "HTTP {code}"),
            Kind::NoAnswer => write!(f, "no answer"),
            Kind::Dns => write!(f, "DNS lookup failed"),
            Kind::NotSent => write!(f, "could not connect or send"),
            Kind::BadResponse => write!(f, "unreadable response"),
        }
    }
}

/// Turn a ureq error into a `Failure`, using what the request managed to do
/// before it failed: only an error after the whole body was sent means the
/// server was reached.
fn classify(e: ureq::Error, marks: &Marks) -> Failure {
    match e {
        ureq::Error::Status(code, r) => Failure {
            kind: Kind::Status(code),
            detail: r.into_string().unwrap_or_default(),
        },
        ureq::Error::Transport(t) => {
            use ureq::ErrorKind;
            let kind = match t.kind() {
                ErrorKind::Io if marks.eof.get().is_some() => Kind::NoAnswer,
                ErrorKind::Dns => Kind::Dns,
                ErrorKind::Io
                | ErrorKind::ConnectionFailed
                | ErrorKind::ProxyConnect
                | ErrorKind::ProxyUnauthorized
                | ErrorKind::InvalidProxyUrl
                | ErrorKind::InsecureRequestHttpsOnly => Kind::NotSent,
                _ => Kind::BadResponse,
            };
            Failure {
                kind,
                detail: t.to_string(),
            }
        }
    }
}

/// The transcription inside a 2xx answer.
fn text_of(json: &serde_json::Value, transcriptions: bool) -> Result<String, Failure> {
    let text = if transcriptions {
        json["text"].as_str().map(str::trim)
    } else {
        json["choices"][0]["message"]["content"]
            .as_str()
            .map(|t| t.trim().trim_matches('"').trim())
    };
    text.map(str::to_string).ok_or_else(|| Failure {
        kind: Kind::BadResponse,
        detail: format!(
            "unexpected response shape: {}",
            truncate(&json.to_string(), 300)
        ),
    })
}

/// Build the request body for the model's endpoint: an OpenAI-style
/// multipart upload for file models, inline base64 audio for chat models.
fn build_body(cfg: &config::Config, wav: &[u8]) -> (Vec<u8>, String) {
    if !uses_transcriptions_endpoint(&cfg.model) {
        // Chat audio models follow instructions, so the prompt becomes an
        // explicit style hint (e.g. colloquial Cantonese output).
        let hint = cfg.stt_prompt.trim();
        let instr: std::borrow::Cow<str> = if hint.is_empty() {
            "Transcribe this audio. Output only the transcription text, nothing else.".into()
        } else {
            format!(
                "Transcribe this audio. Style hint: {hint}\nOutput only the transcription text, nothing else."
            )
            .into()
        };
        let b64 = base64::engine::general_purpose::STANDARD.encode(wav);
        let body = serde_json::json!({
            "model": cfg.model,
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": instr},
                    {"type": "input_audio", "input_audio": {"data": b64, "format": "wav"}}
                ]
            }]
        });
        // `Display` on a json! value is its compact JSON form.
        return (body.to_string().into_bytes(), "application/json".into());
    }
    const BOUNDARY: &str = "----byokstt7f3a91c2";
    let mut body = Vec::with_capacity(wav.len() + 512);
    body.extend_from_slice(
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{}\r\n",
            cfg.model
        )
        .as_bytes(),
    );
    // Whisper-style `prompt` field: honored by OpenAI/Groq/self-hosted
    // endpoints; OpenRouter accepts but ignores it (harmless).
    let p = cfg.stt_prompt.trim();
    if !p.is_empty() {
        body.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\n{p}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(wav);
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    (body, format!("multipart/form-data; boundary={BOUNDARY}"))
}

/// The failure worth showing the user, with the attempt it came from.
fn final_failure(failures: &[(usize, Failure)]) -> &(usize, Failure) {
    failures
        .iter()
        .min_by_key(|(_, f)| f.kind.rank())
        .expect("race reports every attempt")
}

/// The balloon text for a failed transcription.
fn failure_message(t: &crate::ui::Texts, f: &Failure, host: &str, model: &str) -> String {
    match f.kind {
        Kind::Status(code @ (401 | 403)) => fill(
            t.err_key_rejected,
            &[("{host}", host), ("{code}", code.to_string().as_str())],
        ),
        Kind::Status(429) => fill(t.err_rate_limited, &[("{host}", host), ("{code}", "")]),
        Kind::Status(code) => format!(
            "{host} returned HTTP {code}: {}",
            truncate(f.detail.trim(), 140)
        ),
        Kind::NoAnswer => fill(
            t.err_timeout,
            &[
                ("{host}", host),
                ("{m}", model),
                ("{n}", DEADLINE.as_secs().to_string().as_str()),
            ],
        ),
        Kind::Dns => fill(t.err_dns, &[("{host}", host), ("{code}", "")]),
        Kind::NotSent => fill(t.err_unreachable, &[("{host}", host), ("{code}", "")]),
        Kind::BadResponse => truncate(&f.detail, 200).to_string(),
    }
}

/// Fill a localized template's placeholders.
fn fill(tpl: &str, vars: &[(&str, &str)]) -> String {
    vars.iter()
        .fold(tpl.to_string(), |s, (k, v)| s.replace(k, v))
}

/// Host part of a URL, for error messages.
fn host_of(url: &str) -> &str {
    url.split("://")
        .nth(1)
        .unwrap_or(url)
        .split('/')
        .next()
        .unwrap_or(url)
}

/// True when the error is the "no API key configured" one.
pub fn is_no_key_error(e: &str) -> bool {
    e.starts_with("no-key:")
}

/// Transcribe a WAV file from disk (used by --test-transcribe).
pub fn transcribe_file(path: &str) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    let take = crate::audio::decode_wav(&bytes)?;
    transcribe_wav(&take.to_wav()).map(|t| t.text)
}

fn truncate(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::{EN, ZH_HK};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn failure(kind: Kind) -> Failure {
        Failure {
            kind,
            detail: "detail".into(),
        }
    }

    /// A `race` starter whose attempt n answers after `plan[n].0` (None =
    /// never), counting how many attempts it is asked to start.
    fn starter(
        plan: Vec<(Duration, Option<Result<&'static str, Kind>>)>,
        launched: &Arc<AtomicUsize>,
    ) -> impl Fn(usize, Instant, Reporter) {
        let launched = Arc::clone(launched);
        move |i, _, tx| {
            launched.fetch_add(1, Ordering::SeqCst);
            let (delay, reply) = plan[i];
            std::thread::spawn(move || {
                std::thread::sleep(delay);
                if let Some(reply) = reply {
                    let _ = tx.send((i, reply.map(str::to_string).map_err(failure)));
                }
            });
        }
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn a_fast_first_attempt_wins_alone() {
        let launched = Arc::new(AtomicUsize::new(0));
        let winner = race(
            &[ms(200), ms(600)],
            ms(2000),
            ms(20),
            starter(
                vec![
                    (ms(20), Some(Ok("first"))),
                    (ms(20), Some(Ok("second"))),
                    (ms(20), Some(Ok("third"))),
                ],
                &launched,
            ),
        )
        .unwrap();
        assert_eq!(winner, (0, "first".to_string()));
        assert_eq!(launched.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_silent_first_attempt_is_hedged_by_the_second() {
        let launched = Arc::new(AtomicUsize::new(0));
        let started = Instant::now();
        let winner = race(
            &[ms(200), ms(600)],
            ms(2000),
            ms(20),
            starter(
                vec![
                    (ms(5000), None),
                    (ms(20), Some(Ok("second"))),
                    (ms(20), Some(Ok("third"))),
                ],
                &launched,
            ),
        )
        .unwrap();
        assert_eq!(winner, (1, "second".to_string()));
        assert_eq!(launched.load(Ordering::SeqCst), 2, "third never needed");
        assert!(
            started.elapsed() < ms(1000),
            "did not wait for the deadline"
        );
    }

    #[test]
    fn a_failed_attempt_starts_the_next_one_at_once() {
        let launched = Arc::new(AtomicUsize::new(0));
        let started = Instant::now();
        let winner = race(
            &[ms(400), ms(800)],
            ms(2000),
            ms(20),
            starter(
                vec![
                    (ms(20), Some(Err(Kind::NotSent))),
                    (ms(20), Some(Ok("second"))),
                    (ms(20), Some(Ok("third"))),
                ],
                &launched,
            ),
        )
        .unwrap();
        assert_eq!(winner, (1, "second".to_string()));
        assert_eq!(launched.load(Ordering::SeqCst), 2);
        assert!(
            started.elapsed() < ms(400),
            "second started before the hedge delay"
        );
    }

    #[test]
    fn a_silent_pair_is_hedged_by_the_third_attempt() {
        let launched = Arc::new(AtomicUsize::new(0));
        let started = Instant::now();
        let winner = race(
            &[ms(30), ms(60)],
            ms(2000),
            ms(20),
            starter(
                vec![
                    (ms(5000), None),
                    (ms(5000), None),
                    (ms(20), Some(Ok("third"))),
                ],
                &launched,
            ),
        )
        .unwrap();
        assert_eq!(winner, (2, "third".to_string()));
        assert_eq!(launched.load(Ordering::SeqCst), 3);
        assert!(started.elapsed() < ms(1000));
    }

    #[test]
    fn every_failure_is_reported_in_attempt_order() {
        let launched = Arc::new(AtomicUsize::new(0));
        let failures = race(
            &[ms(200), ms(400)],
            ms(2000),
            ms(20),
            starter(
                vec![
                    (ms(10), Some(Err(Kind::NotSent))),
                    (ms(10), Some(Err(Kind::NoAnswer))),
                    (ms(10), Some(Err(Kind::Status(400)))),
                ],
                &launched,
            ),
        )
        .unwrap_err();
        let kinds: Vec<Kind> = failures.iter().map(|(_, f)| f.kind).collect();
        assert_eq!(kinds, [Kind::NotSent, Kind::NoAnswer, Kind::Status(400)]);
    }

    #[test]
    fn a_deadline_ends_attempts_that_never_answer() {
        let failures = race(&[ms(20), ms(40)], ms(80), ms(10), |_, _, _| {}).unwrap_err();
        assert_eq!(
            failures.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
            [0, 1, 2]
        );
        assert!(failures.iter().all(|(_, f)| f.kind == Kind::NotSent));
    }

    #[test]
    fn the_shown_failure_prefers_what_the_server_said() {
        let failures = vec![
            (0, failure(Kind::NoAnswer)),
            (1, failure(Kind::Status(400))),
            (2, failure(Kind::NotSent)),
        ];
        assert_eq!(final_failure(&failures).1.kind, Kind::Status(400));

        let failures = vec![(0, failure(Kind::NotSent)), (1, failure(Kind::NoAnswer))];
        assert_eq!(final_failure(&failures).1.kind, Kind::NoAnswer);

        // Among equals, the earliest attempt is named.
        let failures = vec![(0, failure(Kind::NoAnswer)), (1, failure(Kind::NoAnswer))];
        assert_eq!(final_failure(&failures).0, 0);
    }

    #[test]
    fn a_stalled_model_is_reported_as_reached_but_unanswered() {
        for t in [&EN, &ZH_HK] {
            let m = failure_message(t, &failure(Kind::NoAnswer), "api.example", "q/asr-1");
            assert!(
                m.contains("api.example") && m.contains("q/asr-1") && m.contains("62"),
                "{m}"
            );
            assert!(!m.contains('{'), "every placeholder filled: {m}");
        }
    }

    #[test]
    fn a_dns_failure_is_not_blamed_on_the_model() {
        for t in [&EN, &ZH_HK] {
            let m = failure_message(t, &failure(Kind::Dns), "api.example", "q/asr-1");
            assert!(m.contains("api.example") && !m.contains("q/asr-1"), "{m}");
        }
    }

    #[test]
    fn a_server_error_keeps_its_short_body() {
        let f = Failure {
            kind: Kind::Status(400),
            detail: "x".repeat(300),
        };
        let m = failure_message(&EN, &f, "api.example", "m");
        assert!(m.starts_with("api.example returned HTTP 400: "), "{m}");
        assert!(
            !m.contains(&"x".repeat(150)),
            "body is capped for the balloon"
        );
    }

    #[test]
    fn the_fallback_keeps_the_primary_settings_unless_overridden() {
        let mut cfg = config::Config {
            api_key: "primary-key".into(),
            api_base: "https://openrouter.ai/api/v1".into(),
            model: "primary".into(),
            ..Default::default()
        };
        assert!(fallback_config(&cfg).is_none());

        cfg.fallback_model = " backup ".into();
        let fb = fallback_config(&cfg).unwrap();
        assert_eq!(
            (fb.model.as_str(), fb.api_key.as_str(), fb.api_base.as_str()),
            ("backup", "primary-key", "https://openrouter.ai/api/v1")
        );

        cfg.fallback_api_key = "groq-key".into();
        cfg.fallback_api_base = "https://api.groq.com/openai/v1".into();
        let fb = fallback_config(&cfg).unwrap();
        assert_eq!(
            (fb.api_key.as_str(), fb.api_base.as_str()),
            ("groq-key", "https://api.groq.com/openai/v1")
        );
    }

    #[test]
    fn the_body_marks_connect_and_upload_phases() {
        let marks = Marks::default();
        let mut body = Body {
            bytes: &[1, 2, 3, 4],
            pos: 0,
            marks: &marks,
        };
        // A read into an empty buffer is not the end of the body.
        assert_eq!(body.read(&mut []).unwrap(), 0);
        assert!(marks.first_read.get().is_some() && marks.eof.get().is_none());
        let mut sink = Vec::new();
        io::copy(&mut body, &mut sink).unwrap();
        assert_eq!(sink, [1, 2, 3, 4]);
        assert!(marks.eof.get().is_some());
    }

    #[test]
    fn file_models_get_a_multipart_body_with_the_wav() {
        let cfg = config::Config {
            model: "qwen/qwen3-asr-1.7b".into(),
            stt_prompt: "廣東話".into(),
            ..Default::default()
        };
        let (body, content_type) = build_body(&cfg, b"RIFF-audio");
        assert!(content_type.starts_with("multipart/form-data; boundary="));
        let body = String::from_utf8(body).unwrap();
        assert!(body.contains("name=\"model\"\r\n\r\nqwen/qwen3-asr-1.7b\r\n"));
        assert!(body.contains("name=\"prompt\"\r\n\r\n廣東話\r\n"));
        assert!(body
            .contains("filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\nRIFF-audio\r\n--"));
        assert!(body.ends_with("--\r\n"));
    }

    #[test]
    fn chat_models_get_inline_base64_audio() {
        let cfg = config::Config {
            model: "google/gemini-2.5-flash-lite".into(),
            ..Default::default()
        };
        let (body, content_type) = build_body(&cfg, b"abc");
        assert_eq!(content_type, "application/json");
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["model"], "google/gemini-2.5-flash-lite");
        assert_eq!(
            json["messages"][0]["content"][1]["input_audio"]["data"],
            "YWJj"
        );
    }
}
