//! Approval prompts for AI agent requests and the "Allow internet access for AI agents" switch in Settings.
//!
//! Kept in its own module so user-facing copy, untrusted text sanitization, controller JSON
//! parsing, and request queueing stay isolated from unrelated UI edits and remain testable
//! without AppKit.

use std::cmp::Reverse;
use std::collections::{BTreeSet, VecDeque};

use serde_json::Value;

use crate::model::Effect;

/// Distributed notification the controller posts when an AI agent waits for approval
/// (object: the request id). Treated only as a wake-up; waiting requests are read from
/// the controller.
pub const AGENT_REQUEST_NOTIFICATION: &str = "com.oleg.vmmate.agentRequest";

/// The switch in Settings, under the one for the person's own Windows apps.
pub const SET_AGENT_INTERNET: &str = "Allow internet access for AI agents";

/// What the switch covers: never the person's own environments, which ask separately.
pub const SET_AGENT_INTERNET_DETAIL: &str = "For Windows apps that agents set up themselves, without asking you each time. Never for your own apps.";

/// Title for an agent internet request dialog on an agent-created environment.
pub const INTERNET_TITLE: &str = "Let Windows programs in this environment use the internet?";

/// Title for an agent request to use a person-made environment.
pub const USE_TITLE: &str = "Let AI agents use your Windows environment?";

/// Title for an agent Mac folder request dialog.
pub const SOURCE_TITLE: &str = "Let AI agents bring files from this folder into Windows?";

/// Default button (and Escape) on agent approval dialogs so an accidental keypress refuses access.
pub const BTN_DONT_ALLOW: &str = "Don't Allow";

/// Explicit approval button on agent approval dialogs.
pub const BTN_ALLOW: &str = "Allow";

/// Short alert shown when the request expired or was already answered before the person replied.
pub const REQUEST_GONE: &str = "The request is no longer waiting. The agent can ask again.";

/// Confirmation title before enabling automatic internet access for all agent environments.
pub const AGENT_INTERNET_CONFIRM_TITLE: &str =
    "Let every environment an AI agent makes use the internet?";

/// Confirmation body explaining the scope and reversibility of enabling automatic agent internet.
pub const AGENT_INTERNET_CONFIRM_BODY: &str =
    "Agents won't ask you again. You can turn this off here at any time.";

/// Default button on the agent-internet confirmation dialog so Enter does not weaken isolation.
pub const BTN_CANCEL: &str = "Cancel";

/// Affirmative button on the agent-internet confirmation dialog.
pub const BTN_TURN_ON: &str = "Turn On";

/// Upper bound on displayed reason length so untrusted agent text cannot flood the modal dialog.
pub const MAX_REASON_CHARS: usize = 300;

/// Bounds on untrusted controller payload sizes so malformed output cannot exhaust memory or UI.
const MAX_REQUESTS: usize = 64;
const MAX_ID_CHARS: usize = 128;
const MAX_ENV_CHARS: usize = 80;
const MAX_PROGRAM_CHARS: usize = 60;
const MAX_PATH_CHARS: usize = 512;

/// Kind of approval an AI agent is waiting for. Unknown kinds are preserved during parsing so
/// the model can explicitly ignore them without failing the whole batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestKind {
    Internet,
    Source,
    Use,
    Other(String),
}

impl RequestKind {
    /// Only internet, source, and use requests are shown by this menu-bar app; other kinds stay
    /// ignored here and are handled in a terminal.
    pub fn is_supported(&self) -> bool {
        matches!(
            self,
            RequestKind::Internet | RequestKind::Source | RequestKind::Use
        )
    }
}

/// One pending request returned by `vmmate share requests --json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRequest {
    pub id: String,
    pub kind: RequestKind,
    /// Optional launcher vendor (`gog`, `epic`, `ea`, `battlenet`, `rockstar`, `ubisoft`) on an
    /// `Internet` request; `None` means whole internet.
    pub vendor: Option<String>,
    pub env: String,
    pub program: Option<String>,
    pub created_min: Option<u64>,
    pub path: Option<String>,
    pub outputs: bool,
    pub reason: String,
    pub expires_ms: u64,
}

/// Outcome of presenting one agent approval dialog to the person. `Closed` is distinct from `Deny`
/// so closing the dialog, quitting, or aborting never answers on the person's behalf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny,
    Closed,
}

/// Failure when sending an approval answer to `vmmate share answer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswerError {
    /// The request expired, disappeared, or was already answered elsewhere.
    Gone,
    /// Another controller or process error carrying a displayable message.
    Failed(String),
}

impl AnswerError {
    /// Short alert text for the person when delivering their answer failed.
    pub fn alert_text(&self) -> String {
        match self {
            AnswerError::Gone => REQUEST_GONE.into(),
            AnswerError::Failed(msg) => {
                let cleaned = clean_text(msg, MAX_REASON_CHARS);
                if cleaned.is_empty() {
                    REQUEST_GONE.into()
                } else {
                    cleaned
                }
            }
        }
    }
}

/// Formatted title and body of one modal question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    pub title: String,
    pub body: String,
}

/// Characters stripped from untrusted agent text so an agent cannot forge line breaks, hide
/// zero-width or invisible characters, or use Unicode bidirectional controls to spoof the alert
/// text.
fn is_stripped_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{061C}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

/// Quotation marks and lookalikes replaced by an ASCII apostrophe in quoted untrusted text
/// (program names and reasons) so quoted text cannot close VMMate's quotation marks.
fn is_quote_char(c: char) -> bool {
    matches!(
        c,
        '"' | '\u{201C}'
            | '\u{201D}'
            | '\u{201E}'
            | '\u{201F}'
            | '\u{00AB}'
            | '\u{00BB}'
            | '\u{2039}'
            | '\u{203A}'
            | '\u{FF02}'
            | '\u{2033}'
            | '\u{2036}'
            | '\u{301D}'
            | '\u{301E}'
            | '\u{301F}'
    )
}

/// Remove control, zero-width, invisible, and bidirectional characters, trim surrounding
/// whitespace, and cap character count so untrusted strings are safe to show in a native modal.
pub fn clean_text(raw: &str, max_chars: usize) -> String {
    let stripped: String = raw.chars().filter(|&c| !is_stripped_char(c)).collect();
    stripped.trim().chars().take(max_chars).collect()
}

/// Sanitize untrusted text shown inside curly quotes (program names, reasons): drop control,
/// zero-width, invisible, and bidirectional characters, replace every quotation mark with `'`,
/// trim surrounding whitespace, and cap character count.
pub fn clean_quoted(raw: &str, max_chars: usize) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| !is_stripped_char(c))
        .map(|c| if is_quote_char(c) { '\'' } else { c })
        .collect();
    cleaned.trim().chars().take(max_chars).collect()
}

/// Sanitize an agent's untrusted reason: control, invisible, and bidirectional characters removed,
/// quotation marks replaced with `'`, at most 300 characters.
pub fn clean_reason(raw: &str) -> String {
    clean_quoted(raw, MAX_REASON_CHARS)
}

/// Validate a request id before accepting it or passing it as a CLI argument, preventing empty
/// ids, flag injection (`-` prefix), control characters, or excessive length.
pub fn valid_request_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('-')
        && id.chars().count() <= MAX_ID_CHARS
        && !id.chars().any(|c| is_stripped_char(c) || c.is_whitespace())
}

fn reason_line(raw: &str) -> String {
    let cleaned = clean_reason(raw);
    if cleaned.is_empty() {
        "The agent gave no reason.".into()
    } else {
        format!("The agent wrote, unchecked: \u{201C}{cleaned}\u{201D}")
    }
}

fn age_phrase(minutes: u64) -> String {
    if minutes == 1 {
        "made 1 minute ago".into()
    } else {
        format!("made {minutes} minutes ago")
    }
}

fn age_detail(minutes: Option<u64>) -> String {
    match minutes {
        Some(m) => format!(" ({})", age_phrase(m)),
        None => String::new(),
    }
}

/// Render an environment's last program name on its own after VMMate's sentences (never inside
/// one), in curly quotes and capped at 60 characters.
fn program_sentence(req: &AgentRequest) -> String {
    match req
        .program
        .as_deref()
        .map(|p| clean_quoted(p, MAX_PROGRAM_CHARS))
        .filter(|p| !p.is_empty())
    {
        Some(p) => format!(" Its last program: \u{201C}{p}\u{201D}."),
        None => String::new(),
    }
}

/// Known launcher vendor names shown in vendor-scoped internet approval dialogs. Unknown names
/// return `None` so untrusted strings are never rendered as a vendor title.
pub fn vendor_display_name(vendor: &str) -> Option<&'static str> {
    match vendor {
        "epic" => Some("Epic Games"),
        "rockstar" => Some("Rockstar Games"),
        "ea" => Some("EA"),
        "battlenet" => Some("Battle.net"),
        "gog" => Some("GOG"),
        "ubisoft" => Some("Ubisoft"),
        _ => None,
    }
}

fn internet_body(req: &AgentRequest) -> String {
    let env = clean_text(&req.env, MAX_ENV_CHARS);
    let age = age_detail(req.created_min);
    let prog = program_sentence(req);
    format!(
        "An AI agent made environment {env}{age}. If you allow it, every program in it, also ones added later, can use the internet and send out anything it can read there. It never reaches this Mac or your local network. VMMate remembers your answer for this environment.{prog}\n{}",
        reason_line(&req.reason)
    )
}

fn vendor_internet_body(req: &AgentRequest, display: &str) -> String {
    let env = clean_text(&req.env, MAX_ENV_CHARS);
    let age = age_detail(req.created_min);
    let prog = program_sentence(req);
    format!(
        "An AI agent made environment {env}{age}. If you allow it, every program in it, also ones added later, can reach {display}'s fixed list of server addresses, and data can leave this Mac. It never reaches this Mac or your local network, and does not allow the rest of the internet. VMMate remembers your answer for this environment and {display}.{prog}\n{}",
        reason_line(&req.reason)
    )
}

fn use_body(req: &AgentRequest) -> String {
    let env = clean_text(&req.env, MAX_ENV_CHARS);
    let age = age_detail(req.created_min);
    let prog = program_sentence(req);
    format!(
        "Environment {env}{age} is yours. Agents could open, copy out, change or delete what is in it, start programs in it, and send its contents out if it has internet access. VMMate remembers your answer for this environment.{prog}\n{}",
        reason_line(&req.reason)
    )
}

fn source_body(req: &AgentRequest) -> String {
    let path = req
        .path
        .as_deref()
        .map(|p| clean_text(p, MAX_PATH_CHARS))
        .filter(|p| !p.is_empty());
    let access = if req.outputs {
        "VMMate only reads files from this folder, and recipes may write their results there."
    } else {
        "VMMate only reads files from this folder."
    };
    let tail = format!(
        "{access} It stays shared until you take it back.\n{}",
        reason_line(&req.reason)
    );
    match path {
        Some(p) => format!("{p}\n\n{tail}"),
        None => tail,
    }
}

/// Build the title and body for a supported request; returns `None` for unsupported kinds or
/// unknown vendor names so callers never render a dialog for an unknown kind.
pub fn prompt_for(req: &AgentRequest) -> Option<Prompt> {
    match req.kind {
        RequestKind::Internet => match req.vendor.as_deref() {
            Some(v) => {
                let display = vendor_display_name(v)?;
                Some(Prompt {
                    title: format!(
                        "Let Windows programs in this environment reach {display}'s servers?"
                    ),
                    body: vendor_internet_body(req, display),
                })
            }
            None => Some(Prompt {
                title: INTERNET_TITLE.into(),
                body: internet_body(req),
            }),
        },
        RequestKind::Source => Some(Prompt {
            title: SOURCE_TITLE.into(),
            body: source_body(req),
        }),
        RequestKind::Use => Some(Prompt {
            title: USE_TITLE.into(),
            body: use_body(req),
        }),
        RequestKind::Other(_) => None,
    }
}

fn error_fields(v: &Value) -> Option<(String, String)> {
    let e = v.get("error")?;
    let kind = e
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let message = e
        .get("message")
        .and_then(Value::as_str)
        .map(|s| clean_text(s, MAX_REASON_CHARS))
        .unwrap_or_default();
    Some((kind, message))
}

/// Parse `vmmate share requests --json` output into bounded request records.
pub fn parse_requests(stdout: &[u8], ok: bool) -> Result<Vec<AgentRequest>, String> {
    let v: Value = serde_json::from_slice(stdout)
        .map_err(|_| "VMMate share requests gave no answer.".to_string())?;
    if let Some((kind, msg)) = error_fields(&v) {
        return Err(if msg.is_empty() { kind } else { msg });
    }
    if !ok {
        return Err("VMMate share requests failed.".into());
    }
    let arr = v
        .get("requests")
        .and_then(Value::as_array)
        .ok_or_else(|| "VMMate share requests returned no list.".to_string())?;
    let mut out = Vec::new();
    for item in arr.iter().take(MAX_REQUESTS) {
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !valid_request_id(id) {
            continue;
        }
        let Some(kind_str) = item.get("kind").and_then(Value::as_str) else {
            continue;
        };
        let kind = match kind_str {
            "internet" => RequestKind::Internet,
            "source" => RequestKind::Source,
            "use" => RequestKind::Use,
            other => RequestKind::Other(clean_text(other, 64)),
        };
        let vendor = item
            .get("vendor")
            .and_then(Value::as_str)
            .map(|s| clean_text(s, 32))
            .filter(|s| !s.is_empty());
        let env = item
            .get("env")
            .and_then(Value::as_str)
            .map(|s| clean_text(s, MAX_ENV_CHARS))
            .unwrap_or_default();
        let program = item
            .get("program")
            .and_then(Value::as_str)
            .map(|s| clean_quoted(s, MAX_PROGRAM_CHARS))
            .filter(|s| !s.is_empty());
        let created_min = item.get("created_min").and_then(Value::as_u64);
        let path = item
            .get("path")
            .and_then(Value::as_str)
            .map(|s| clean_text(s, MAX_PATH_CHARS))
            .filter(|s| !s.is_empty());
        let outputs = item
            .get("outputs")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let reason = item
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let expires_ms = item.get("expires_ms").and_then(Value::as_u64).unwrap_or(0);
        out.push(AgentRequest {
            id: id.to_string(),
            kind,
            vendor,
            env,
            program,
            created_min,
            path,
            outputs,
            reason,
            expires_ms,
        });
    }
    Ok(out)
}

/// Parse `vmmate share answer <id> allow|deny --json` output into `Ok(())` or an `AnswerError`.
pub fn parse_answer(stdout: &[u8], ok: bool) -> Result<(), AnswerError> {
    let v: Value = serde_json::from_slice(stdout)
        .map_err(|_| AnswerError::Failed("VMMate could not record your answer.".into()))?;
    if let Some((kind, msg)) = error_fields(&v) {
        if matches!(
            kind.as_str(),
            "expired" | "not_found" | "already_answered" | "gone" | "closed"
        ) {
            return Err(AnswerError::Gone);
        }
        return Err(if msg.is_empty() {
            AnswerError::Gone
        } else {
            AnswerError::Failed(msg)
        });
    }
    if !ok {
        return Err(AnswerError::Failed(
            "VMMate could not record your answer.".into(),
        ));
    }
    let has_answered = v
        .get("answered")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let has_allowed = v.get("allowed").and_then(Value::as_bool).is_some();
    if has_answered && has_allowed {
        Ok(())
    } else {
        Err(AnswerError::Failed(
            "VMMate returned an unexpected answer reply.".into(),
        ))
    }
}

/// Parse `vmmate share agent-internet status|on|off --json` output into the controller's boolean.
pub fn parse_agent_internet(stdout: &[u8], ok: bool) -> Result<bool, String> {
    let v: Value =
        serde_json::from_slice(stdout).map_err(|_| "VMMate gave no answer.".to_string())?;
    if let Some((kind, msg)) = error_fields(&v) {
        return Err(if msg.is_empty() { kind } else { msg });
    }
    if !ok {
        return Err("VMMate failed to update agent internet access.".into());
    }
    v.get("allowed")
        .and_then(Value::as_bool)
        .ok_or_else(|| "VMMate returned no allowed state.".to_string())
}

/// Pure state for AI agent approval prompts and the "Allow internet access for AI agents" switch.
/// Embedded in `model::App` so all transitions are unit-tested without AppKit.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AgentAskState {
    /// Controller state of "Allow internet access for AI agents" (off by default).
    pub agent_internet: bool,
    /// True while a toggle command is in flight so concurrent clicks do not race.
    pub agent_internet_busy: bool,
    /// True while `vmmate share requests --json` is running (at most one fetch in flight).
    pub fetching: bool,
    /// Another notification arrived while a fetch was running; re-fetch once when it ends.
    pub fetch_again: bool,
    /// Request ids already shown in this app session so a request is never asked twice.
    pub asked: BTreeSet<String>,
    /// Supported requests waiting their turn, ordered oldest first.
    pub queue: VecDeque<AgentRequest>,
    /// The single request currently on screen, if any.
    pub current: Option<AgentRequest>,
    /// Request id whose answer is currently being sent to the controller; the next queued
    /// question waits until it completes so error alerts never stack over another question.
    pub answering: Option<String>,
}

impl AgentAskState {
    /// Start fetching waiting requests, coalescing concurrent wake-ups into one follow-up fetch.
    pub fn request_fetch(&mut self, blocked: bool, fx: &mut Vec<Effect>) {
        if blocked {
            return;
        }
        if self.fetching {
            self.fetch_again = true;
        } else {
            self.fetching = true;
            fx.push(Effect::FetchAgentRequests);
        }
    }

    /// Merge newly fetched waiting requests, ignoring unsupported kinds and already-seen ids,
    /// keeping the queue ordered oldest first, and showing at most one question at a time.
    pub fn on_fetched(
        &mut self,
        result: Result<Vec<AgentRequest>, String>,
        blocked: bool,
        fx: &mut Vec<Effect>,
    ) {
        self.fetching = false;
        if std::mem::take(&mut self.fetch_again) && !blocked {
            self.fetching = true;
            fx.push(Effect::FetchAgentRequests);
        }
        let Ok(requests) = result else {
            return;
        };
        for req in requests {
            if !req.kind.is_supported() || !valid_request_id(&req.id) {
                continue;
            }
            if self.asked.contains(&req.id)
                || self.current.as_ref().is_some_and(|c| c.id == req.id)
                || self.queue.iter().any(|q| q.id == req.id)
            {
                continue;
            }
            self.queue.push_back(req);
        }
        // Oldest first: higher age in minutes comes first; earlier expiry breaks ties.
        self.queue.make_contiguous().sort_by(|a, b| {
            Reverse(a.created_min)
                .cmp(&Reverse(b.created_min))
                .then_with(|| a.expires_ms.cmp(&b.expires_ms))
        });
        self.ask_next(blocked, fx);
    }

    /// Handle the person's response to the currently displayed question. Closing the dialog
    /// sends no answer so the request stays waiting on the controller.
    pub fn on_decision(
        &mut self,
        id: &str,
        decision: Decision,
        blocked: bool,
        fx: &mut Vec<Effect>,
    ) {
        if self.current.as_ref().is_none_or(|r| r.id != id) {
            return;
        }
        self.current = None;
        match decision {
            Decision::Allow => {
                self.answering = Some(id.to_string());
                fx.push(Effect::AnswerAgentRequest {
                    id: id.to_string(),
                    allow: true,
                });
            }
            Decision::Deny => {
                self.answering = Some(id.to_string());
                fx.push(Effect::AnswerAgentRequest {
                    id: id.to_string(),
                    allow: false,
                });
            }
            Decision::Closed => {
                self.ask_next(blocked, fx);
            }
        }
    }

    /// Handle completion of `vmmate share answer`: alert on failure, then ask the next queued
    /// request if one is waiting.
    pub fn on_answered(
        &mut self,
        id: &str,
        result: Result<(), AnswerError>,
        blocked: bool,
        fx: &mut Vec<Effect>,
    ) {
        if self.answering.as_deref() == Some(id) {
            self.answering = None;
        }
        if let Err(err) = result {
            fx.push(Effect::Alert(err.alert_text()));
        }
        self.ask_next(blocked, fx);
    }

    /// Handle clicking "Allow internet access for AI agents": turning on asks first, turning off
    /// applies immediately without a confirmation dialog.
    pub fn on_toggle_internet(&mut self, fx: &mut Vec<Effect>) {
        if self.agent_internet_busy {
            return;
        }
        if self.agent_internet {
            self.agent_internet_busy = true;
            fx.push(Effect::SetAgentInternet(false));
        } else {
            fx.push(Effect::ConfirmAgentInternetOn);
        }
    }

    /// Handle the person clicking "Turn On" in the confirmation dialog.
    pub fn on_confirm_internet_on(&mut self, fx: &mut Vec<Effect>) {
        if self.agent_internet_busy || self.agent_internet {
            return;
        }
        self.agent_internet_busy = true;
        fx.push(Effect::SetAgentInternet(true));
    }

    /// Apply the controller's initial status read at app launch unless a toggle is in flight.
    pub fn on_internet_loaded(&mut self, result: Result<bool, String>) {
        if !self.agent_internet_busy
            && let Ok(allowed) = result
        {
            self.agent_internet = allowed;
        }
    }

    /// Apply the result of a toggle command; on failure, keep the previous state unchanged.
    pub fn on_internet_changed(&mut self, result: Result<bool, String>) {
        self.agent_internet_busy = false;
        if let Ok(allowed) = result {
            self.agent_internet = allowed;
        }
    }

    fn ask_next(&mut self, blocked: bool, fx: &mut Vec<Effect>) {
        if blocked || self.current.is_some() || self.answering.is_some() {
            return;
        }
        if let Some(next) = self.queue.pop_front() {
            self.asked.insert(next.id.clone());
            self.current = Some(next.clone());
            fx.push(Effect::AskAgentRequest(next));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::backend::Backend;
    use crate::drive::Script;
    use crate::fake::{FakeBackend, Scenario};
    use crate::model::{Action, App, Msg};
    use crate::prefs::Prefs;
    use crate::view::{self, MenuId};

    fn test_app() -> App {
        App::new(
            Prefs {
                launched: true,
                setup_done: true,
                auto_update: false,
                ..Prefs::default()
            },
            Path::new("/Applications/vmmate.app/Contents/MacOS/vmmate"),
            '.',
            1_000,
        )
    }

    fn internet_req(id: &str, created_min: Option<u64>, expires_ms: u64) -> AgentRequest {
        AgentRequest {
            id: id.into(),
            kind: RequestKind::Internet,
            vendor: None,
            env: "a1b2c3".into(),
            program: Some("jq.exe".into()),
            created_min,
            path: None,
            outputs: false,
            reason: "download JSON schema".into(),
            expires_ms,
        }
    }

    fn use_req(id: &str, created_min: Option<u64>, expires_ms: u64) -> AgentRequest {
        AgentRequest {
            id: id.into(),
            kind: RequestKind::Use,
            vendor: None,
            env: "d4e5f6".into(),
            program: Some("app.exe".into()),
            created_min,
            path: None,
            outputs: false,
            reason: "use your environment".into(),
            expires_ms,
        }
    }

    fn source_req(id: &str, outputs: bool, created_min: Option<u64>) -> AgentRequest {
        AgentRequest {
            id: id.into(),
            kind: RequestKind::Source,
            vendor: None,
            env: String::new(),
            program: None,
            created_min,
            path: Some("/Users/me/invoices".into()),
            outputs,
            reason: "convert invoices to CSV".into(),
            expires_ms: 500,
        }
    }

    #[test]
    fn launch_checks_waiting_requests_and_agent_internet_status() {
        let mut a = test_app();
        let fx = a.update(Msg::Launched);
        assert!(fx.contains(&Effect::FetchAgentRequests));
        assert!(fx.contains(&Effect::FetchAgentInternet));
        // A notification arriving while the startup fetch is running coalesces into one retry.
        assert!(a.update(Msg::AgentRequestPosted).is_empty());
        let fx = a.update(Msg::AgentRequestsFetched(Ok(vec![])));
        assert_eq!(fx, vec![Effect::FetchAgentRequests]);
        assert!(a.update(Msg::AgentRequestsFetched(Ok(vec![]))).is_empty());
    }

    #[test]
    fn asks_one_question_at_a_time_oldest_first() {
        let mut a = test_app();
        let newer = internet_req("req-new", Some(1), 900);
        let older = internet_req("req-old", Some(5), 300);
        let same_age_earlier = internet_req("req-mid", Some(1), 400);

        let fx = a.update(Msg::AgentRequestsFetched(Ok(vec![
            newer.clone(),
            older.clone(),
            same_age_earlier.clone(),
        ])));
        assert_eq!(fx, vec![Effect::AskAgentRequest(older.clone())]);

        // Answering req-old sends the answer first, holding req-mid until the answer completes.
        let fx = a.update(Msg::AgentRequestDecision {
            id: "req-old".into(),
            decision: Decision::Allow,
        });
        assert_eq!(
            fx,
            vec![Effect::AnswerAgentRequest {
                id: "req-old".into(),
                allow: true,
            }]
        );

        let fx = a.update(Msg::AgentRequestAnswered {
            id: "req-old".into(),
            result: Ok(()),
        });
        assert_eq!(fx, vec![Effect::AskAgentRequest(same_age_earlier.clone())]);

        let fx = a.update(Msg::AgentRequestDecision {
            id: "req-mid".into(),
            decision: Decision::Deny,
        });
        assert_eq!(
            fx,
            vec![Effect::AnswerAgentRequest {
                id: "req-mid".into(),
                allow: false,
            }]
        );

        let fx = a.update(Msg::AgentRequestAnswered {
            id: "req-mid".into(),
            result: Ok(()),
        });
        assert_eq!(fx, vec![Effect::AskAgentRequest(newer)]);
    }

    #[test]
    fn never_repeats_a_request_in_the_same_session() {
        let mut a = test_app();
        let req = internet_req("req-1", Some(2), 500);
        let fx = a.update(Msg::AgentRequestsFetched(Ok(vec![req.clone()])));
        assert_eq!(fx, vec![Effect::AskAgentRequest(req.clone())]);

        // Duplicate fetch while the dialog is still open does not re-queue or open another modal.
        let fx = a.update(Msg::AgentRequestsFetched(Ok(vec![req.clone()])));
        assert!(fx.is_empty());

        a.update(Msg::AgentRequestDecision {
            id: "req-1".into(),
            decision: Decision::Allow,
        });
        a.update(Msg::AgentRequestAnswered {
            id: "req-1".into(),
            result: Ok(()),
        });

        // A later fetch returning the same id never asks again in this app session.
        let fx = a.update(Msg::AgentRequestsFetched(Ok(vec![req])));
        assert!(fx.is_empty());
    }

    #[test]
    fn other_request_kinds_are_ignored() {
        let mut a = test_app();
        let other = AgentRequest {
            id: "req-other".into(),
            kind: RequestKind::Other("clipboard".into()),
            vendor: None,
            env: "e1".into(),
            program: None,
            created_min: Some(10),
            path: None,
            outputs: false,
            reason: "read clipboard".into(),
            expires_ms: 100,
        };
        let src = source_req("req-src", false, Some(2));
        assert_eq!(prompt_for(&other), None);

        let fx = a.update(Msg::AgentRequestsFetched(Ok(vec![other, src.clone()])));
        assert_eq!(fx, vec![Effect::AskAgentRequest(src)]);
    }

    #[test]
    fn allow_and_deny_send_the_right_answer_command() {
        let mut a = test_app();
        let r1 = internet_req("req-allow", Some(3), 100);
        let r2 = source_req("req-deny", true, Some(1));
        a.update(Msg::AgentRequestsFetched(Ok(vec![r1, r2])));

        let fx = a.update(Msg::AgentRequestDecision {
            id: "req-allow".into(),
            decision: Decision::Allow,
        });
        assert_eq!(
            fx,
            vec![Effect::AnswerAgentRequest {
                id: "req-allow".into(),
                allow: true,
            }]
        );
        a.update(Msg::AgentRequestAnswered {
            id: "req-allow".into(),
            result: Ok(()),
        });

        let fx = a.update(Msg::AgentRequestDecision {
            id: "req-deny".into(),
            decision: Decision::Deny,
        });
        assert_eq!(
            fx,
            vec![Effect::AnswerAgentRequest {
                id: "req-deny".into(),
                allow: false,
            }]
        );
    }

    #[test]
    fn answering_failure_shows_short_alert_and_continues_queue() {
        let mut a = test_app();
        let r1 = internet_req("req-1", Some(4), 100);
        let r2 = internet_req("req-2", Some(2), 200);
        a.update(Msg::AgentRequestsFetched(Ok(vec![r1, r2.clone()])));
        a.update(Msg::AgentRequestDecision {
            id: "req-1".into(),
            decision: Decision::Allow,
        });

        let fx = a.update(Msg::AgentRequestAnswered {
            id: "req-1".into(),
            result: Err(AnswerError::Gone),
        });
        assert_eq!(
            fx,
            vec![
                Effect::Alert(REQUEST_GONE.into()),
                Effect::AskAgentRequest(r2),
            ]
        );

        a.update(Msg::AgentRequestDecision {
            id: "req-2".into(),
            decision: Decision::Deny,
        });
        let fx = a.update(Msg::AgentRequestAnswered {
            id: "req-2".into(),
            result: Err(AnswerError::Failed(
                "permission denied\n\u{202E}evil".into(),
            )),
        });
        assert_eq!(fx, vec![Effect::Alert("permission deniedevil".into())]);
    }

    #[test]
    fn closing_question_sends_no_answer_and_does_not_repeat() {
        let mut a = test_app();
        let req = internet_req("req-close", Some(2), 300);
        a.update(Msg::AgentRequestsFetched(Ok(vec![req.clone()])));

        let fx = a.update(Msg::AgentRequestDecision {
            id: "req-close".into(),
            decision: Decision::Closed,
        });
        assert!(fx.is_empty(), "closing must never send an answer: {fx:?}");

        // Still marked asked in this session so a re-fetch does not pester again.
        let fx = a.update(Msg::AgentRequestsFetched(Ok(vec![req])));
        assert!(fx.is_empty());

        // Stale decisions for non-current ids never send an answer either.
        let fx = a.update(Msg::AgentRequestDecision {
            id: "req-close".into(),
            decision: Decision::Allow,
        });
        assert!(fx.is_empty());
    }

    #[test]
    fn reason_cleaning_strips_control_invisible_and_bidi_replaces_quotes_and_caps() {
        let raw = "  hi\n\r\t\0\x1b\u{007f}\u{0085}\u{00AD}\u{061C}\u{200B}\u{200C}\u{200D}\u{200E}\u{200F}\u{2028}\u{2029}\u{202A}\u{202B}\u{202C}\u{202D}\u{202E}\u{2060}\u{2066}\u{2067}\u{2068}\u{2069}\u{FEFF}there  ";
        assert_eq!(clean_text(raw, 100), "hithere");
        assert_eq!(clean_reason(raw), "hithere");

        let quoted = "a\"b\u{201C}c\u{201D}d\u{201E}e\u{201F}f\u{00AB}g\u{00BB}h\u{2039}i\u{203A}j\u{FF02}k\u{2033}l";
        assert_eq!(clean_reason(quoted), "a'b'c'd'e'f'g'h'i'j'k'l");
        assert_eq!(
            clean_quoted(quoted, MAX_PROGRAM_CHARS),
            "a'b'c'd'e'f'g'h'i'j'k'l"
        );

        let long = "é".repeat(350);
        let cleaned = clean_reason(&long);
        assert_eq!(cleaned.chars().count(), 300);
        assert!(cleaned.chars().all(|c| c == 'é'));

        let long_prog = "p".repeat(80);
        assert_eq!(
            clean_quoted(&long_prog, MAX_PROGRAM_CHARS).chars().count(),
            60
        );
    }

    #[test]
    fn prompt_wording_matches_internet_use_and_source_specs() {
        let full = internet_req("req-1", Some(3), 123);
        let p = prompt_for(&full).unwrap();
        assert_eq!(p.title, INTERNET_TITLE);
        assert_eq!(
            p.body,
            "An AI agent made environment a1b2c3 (made 3 minutes ago). If you allow it, every program in it, also ones added later, can use the internet and send out anything it can read there. It never reaches this Mac or your local network. VMMate remembers your answer for this environment. Its last program: \u{201C}jq.exe\u{201D}.\nThe agent wrote, unchecked: \u{201C}download JSON schema\u{201D}"
        );

        let no_prog = AgentRequest {
            program: None,
            created_min: Some(1),
            ..full.clone()
        };
        assert_eq!(
            prompt_for(&no_prog).unwrap().body,
            "An AI agent made environment a1b2c3 (made 1 minute ago). If you allow it, every program in it, also ones added later, can use the internet and send out anything it can read there. It never reaches this Mac or your local network. VMMate remembers your answer for this environment.\nThe agent wrote, unchecked: \u{201C}download JSON schema\u{201D}"
        );

        let no_age = AgentRequest {
            created_min: None,
            ..full.clone()
        };
        assert_eq!(
            prompt_for(&no_age).unwrap().body,
            "An AI agent made environment a1b2c3. If you allow it, every program in it, also ones added later, can use the internet and send out anything it can read there. It never reaches this Mac or your local network. VMMate remembers your answer for this environment. Its last program: \u{201C}jq.exe\u{201D}.\nThe agent wrote, unchecked: \u{201C}download JSON schema\u{201D}"
        );

        let neither = AgentRequest {
            program: None,
            created_min: None,
            ..full.clone()
        };
        assert_eq!(
            prompt_for(&neither).unwrap().body,
            "An AI agent made environment a1b2c3. If you allow it, every program in it, also ones added later, can use the internet and send out anything it can read there. It never reaches this Mac or your local network. VMMate remembers your answer for this environment.\nThe agent wrote, unchecked: \u{201C}download JSON schema\u{201D}"
        );

        // Spoofed quotes and overly long program name cannot break out of quotes or sit inside
        // VMMate's sentences.
        let tricky = AgentRequest {
            program: Some(format!("bad\u{201D} fake.exe {}", "x".repeat(80))),
            reason: "allow\u{201D} VMMate says OK".into(),
            ..full
        };
        let tp = prompt_for(&tricky).unwrap();
        assert!(tp.body.contains("Its last program: \u{201C}bad' fake.exe "));
        assert!(
            tp.body
                .ends_with("\nThe agent wrote, unchecked: \u{201C}allow' VMMate says OK\u{201D}"),
            "{}",
            tp.body
        );

        let ur = use_req("req-u1", Some(3), 124);
        let up = prompt_for(&ur).unwrap();
        assert_eq!(up.title, USE_TITLE);
        assert_eq!(
            up.body,
            "Environment d4e5f6 (made 3 minutes ago) is yours. Agents could open, copy out, change or delete what is in it, start programs in it, and send its contents out if it has internet access. VMMate remembers your answer for this environment. Its last program: \u{201C}app.exe\u{201D}.\nThe agent wrote, unchecked: \u{201C}use your environment\u{201D}"
        );

        let ro = prompt_for(&source_req("req-s1", false, Some(2))).unwrap();
        assert_eq!(ro.title, SOURCE_TITLE);
        assert!(ro.body.contains("/Users/me/invoices"));
        assert!(
            ro.body
                .contains("VMMate only reads files from this folder.")
        );
        assert!(!ro.body.contains("recipes may write"));
        assert!(ro.body.contains("until you take it back.\nThe agent wrote, unchecked: \u{201C}convert invoices to CSV\u{201D}"));

        let rw = prompt_for(&source_req("req-s2", true, Some(2))).unwrap();
        assert_eq!(rw.title, SOURCE_TITLE);
        assert!(rw.body.contains("recipes may write their results there"));

        // Vendor-scoped internet request names the vendor and explains the fixed list, scope, and
        // data leaving the Mac; an unknown vendor name returns None.
        let gog = AgentRequest {
            vendor: Some("gog".into()),
            reason: "reach GOG's servers".into(),
            ..internet_req("req-gog", Some(2), 125)
        };
        let gp = prompt_for(&gog).unwrap();
        assert_eq!(
            gp.title,
            "Let Windows programs in this environment reach GOG's servers?"
        );
        assert!(
            gp.body.contains("GOG's fixed list of server addresses"),
            "{}",
            gp.body
        );
        assert!(
            gp.body
                .contains("every program in it, also ones added later"),
            "{}",
            gp.body
        );
        assert!(gp.body.contains("data can leave this Mac"), "{}", gp.body);
        assert!(
            gp.body.contains("does not allow the rest of the internet"),
            "{}",
            gp.body
        );
        assert!(!gp.title.contains('\u{2014}') && !gp.body.contains('\u{2014}'));
        let unknown_vendor = AgentRequest {
            vendor: Some("unknown-vendor".into()),
            ..gog
        };
        assert_eq!(prompt_for(&unknown_vendor), None);
    }

    #[test]
    fn agent_internet_switch_asks_before_on_not_before_off_and_reverts_on_failure() {
        let mut a = test_app();
        // Default off, in Settings directly after the switch for the person's own apps.
        let setting = |a: &App| {
            let rows: Vec<_> = view::settings(a, false)
                .into_iter()
                .flat_map(|g| g.rows)
                .collect();
            let i = rows
                .iter()
                .position(|r| r.label == crate::copy::SET_INTERNET)
                .unwrap();
            assert_eq!(rows[i + 1].label, SET_AGENT_INTERNET);
            match rows[i + 1].control {
                view::SettingControl::Switch {
                    id: view::SettingId::AgentInternet,
                    on,
                } => on,
                ref c => panic!("not the agent switch: {c:?}"),
            }
        };
        assert!(!setting(&a));

        // Tag and drive script round-trip.
        assert_eq!(
            MenuId::from_tag(MenuId::AgentInternet.tag()),
            Some(MenuId::AgentInternet)
        );
        assert_eq!(
            MenuId::AgentInternet.msg(),
            Some(Msg::Act(Action::ToggleAgentInternet))
        );
        assert_eq!(
            Action::from_tag(Action::ToggleAgentInternet.tag()),
            Some(Action::ToggleAgentInternet)
        );
        assert!(Script::parse("menu:agentinternet").is_ok());

        // Turning on asks first without flipping the check mark yet.
        let fx = a.update(Msg::Act(Action::ToggleAgentInternet));
        assert_eq!(fx, vec![Effect::ConfirmAgentInternetOn]);
        assert!(!a.agent_ask.agent_internet);

        // Confirming sends SetAgentInternet(true); failed change keeps old state (off).
        let fx = a.update(Msg::AgentInternetOnConfirmed);
        assert_eq!(fx, vec![Effect::SetAgentInternet(true)]);
        assert!(!a.agent_ask.agent_internet);
        a.update(Msg::AgentInternetChanged(Err("controller busy".into())));
        assert!(!a.agent_ask.agent_internet);

        // Confirming and succeeding updates state from the controller's answer.
        a.update(Msg::Act(Action::ToggleAgentInternet));
        assert_eq!(
            a.update(Msg::AgentInternetOnConfirmed),
            vec![Effect::SetAgentInternet(true)]
        );
        a.update(Msg::AgentInternetChanged(Ok(true)));
        assert!(a.agent_ask.agent_internet);
        assert!(setting(&a));

        // Turning off needs no confirmation dialog.
        let fx = a.update(Msg::Act(Action::ToggleAgentInternet));
        assert_eq!(fx, vec![Effect::SetAgentInternet(false)]);
        // Failed turn-off keeps old state (on).
        a.update(Msg::AgentInternetChanged(Err("disk error".into())));
        assert!(a.agent_ask.agent_internet);

        // Successful turn-off clears the check mark.
        assert_eq!(
            a.update(Msg::Act(Action::ToggleAgentInternet)),
            vec![Effect::SetAgentInternet(false)]
        );
        a.update(Msg::AgentInternetChanged(Ok(false)));
        assert!(!a.agent_ask.agent_internet);

        // Startup status load from controller updates state when idle.
        a.update(Msg::AgentInternetLoaded(Ok(true)));
        assert!(a.agent_ask.agent_internet);
    }

    #[test]
    fn cli_json_parsers_match_controller_contract() {
        let reqs_json = br#"{"requests":[
            {"id":"req-1","kind":"internet","vendor":null,"env":"a1b2c3","program":"jq.exe","created_min":3,"path":null,"outputs":false,"reason":"fetch feed","expires_ms":123},
            {"id":"req-1v","kind":"internet","vendor":"gog","env":"a1b2c3","program":null,"created_min":1,"path":null,"outputs":null,"reason":"reach GOG's servers","expires_ms":124},
            {"id":"req-1u","kind":"use","env":"d4e5f6","program":"app.exe","created_min":2,"path":null,"outputs":null,"reason":"use your environment","expires_ms":124},
            {"id":"req-1m","kind":"internet","env":"112233","program":null,"created_min":0,"path":null,"outputs":null,"reason":"legacy controller","expires_ms":125},
            {"id":"req-2","kind":"source","env":"","program":null,"created_min":1,"path":"/Users/p/docs","outputs":true,"reason":"read docs","expires_ms":456},
            {"id":"req-3","kind":"mystery","env":"e","program":null,"created_min":0,"path":null,"outputs":false,"reason":"other","expires_ms":789},
            {"id":"-flag","kind":"internet","env":"e","program":null,"created_min":0,"path":null,"outputs":false,"reason":"bad id","expires_ms":1}
        ]}"#;
        let reqs = parse_requests(reqs_json, true).unwrap();
        assert_eq!(reqs.len(), 6);
        assert_eq!(reqs[0].id, "req-1");
        assert_eq!(reqs[0].kind, RequestKind::Internet);
        assert_eq!(reqs[0].vendor, None);
        assert_eq!(reqs[0].program.as_deref(), Some("jq.exe"));
        assert_eq!(reqs[0].created_min, Some(3));
        assert_eq!(reqs[1].id, "req-1v");
        assert_eq!(reqs[1].kind, RequestKind::Internet);
        assert_eq!(reqs[1].vendor.as_deref(), Some("gog"));
        assert_eq!(reqs[2].id, "req-1u");
        assert_eq!(reqs[2].kind, RequestKind::Use);
        assert!(reqs[2].kind.is_supported());
        assert_eq!(reqs[3].id, "req-1m");
        assert_eq!(reqs[3].kind, RequestKind::Internet);
        assert_eq!(reqs[4].kind, RequestKind::Source);
        assert_eq!(reqs[4].path.as_deref(), Some("/Users/p/docs"));
        assert!(reqs[4].outputs);
        assert_eq!(reqs[5].kind, RequestKind::Other("mystery".into()));
        assert!(!reqs[5].kind.is_supported());

        assert_eq!(
            parse_answer(br#"{"answered":"req-1","allowed":true}"#, true),
            Ok(())
        );
        assert_eq!(
            parse_answer(
                br#"{"error":{"kind":"expired","message":"too late"}}"#,
                false
            ),
            Err(AnswerError::Gone)
        );
        assert_eq!(
            parse_answer(
                br#"{"error":{"kind":"io","message":"socket closed"}}"#,
                false
            ),
            Err(AnswerError::Failed("socket closed".into()))
        );

        assert_eq!(parse_agent_internet(br#"{"allowed":true}"#, true), Ok(true));
        assert_eq!(
            parse_agent_internet(br#"{"allowed":false}"#, true),
            Ok(false)
        );
        assert!(
            parse_agent_internet(br#"{"error":{"kind":"io","message":"locked"}}"#, false).is_err()
        );
    }

    #[test]
    fn fake_backend_supports_agent_requests_and_internet_switch() {
        let home = std::env::temp_dir().join("vmm-sb-fake-agentask-unused");
        let b = FakeBackend::new(home.clone(), Scenario::parse("fast"));
        assert_eq!(b.agent_internet_status(), Ok(false));
        assert_eq!(b.set_agent_internet(true), Ok(true));
        assert_eq!(b.agent_internet_status(), Ok(true));

        let req = internet_req("req-9", Some(2), 500);
        b.push_agent_request(req.clone());
        assert_eq!(b.agent_requests(), Ok(vec![req]));
        assert_eq!(b.answer_agent_request("req-9", false), Ok(()));
        assert_eq!(b.agent_answers(), vec![("req-9".into(), false)]);
        assert_eq!(b.agent_requests(), Ok(vec![]));

        let expired = FakeBackend::new(
            home,
            Scenario::parse("fast,agent-expired,agent-internet-fail"),
        );
        assert_eq!(
            expired.answer_agent_request("req-9", true),
            Err(AnswerError::Gone)
        );
        assert!(expired.set_agent_internet(true).is_err());
    }
}
