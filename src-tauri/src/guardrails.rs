use super::AppState;
use iristty_core::diagnostics::LogLevel;
use iristty_core::guardrail::{
    assess, keyboard_sequence, sanitize, terminal_report, visible_preview, Assessment, Finding,
    InputLine, Severity,
};
use iristty_core::session::SessionTransport;
use iristty_hooks::GuardrailDecision;
use serde::Serialize;
use serde_json::json;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

static NEXT_REVIEW: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Serialize, Zeroize, ZeroizeOnDrop)]
#[serde(rename_all = "camelCase")]
pub(super) struct InputReview {
    id: String,
    host: String,
    original_preview: String,
    sanitized_preview: String,
    #[zeroize(skip)]
    severity: Severity,
    #[zeroize(skip)]
    findings: Vec<Finding>,
    requires_sanitization: bool,
    has_sendable_input: bool,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(super) enum InputOutcome {
    Sent,
    Review { review: InputReview },
}

struct PendingInput {
    review: InputReview,
    payload: Zeroizing<Vec<u8>>,
    candidate: Zeroizing<String>,
    next_line: InputLine,
}

#[derive(Default)]
pub(super) struct GuardedInput {
    line: InputLine,
    pending: Option<PendingInput>,
}

fn transport(state: &AppState, session_id: &str) -> Result<Arc<dyn SessionTransport>, String> {
    state
        .sessions
        .lock()
        .map_err(|_| "session map lock poisoned".to_string())?
        .get(session_id)
        .cloned()
        .ok_or_else(|| "session is no longer available".to_string())
}

fn apply_hook(assessment: &mut Assessment, decision: GuardrailDecision) {
    match decision {
        GuardrailDecision::Allow => {}
        GuardrailDecision::Deny { .. } => assessment.add(Finding::ExtensionPolicy, Severity::Block),
        GuardrailDecision::RequireConfirmation {
            require_hostname_input,
            ..
        } => {
            assessment.add(
                Finding::ExtensionPolicy,
                if require_hostname_input {
                    Severity::ConfirmHost
                } else {
                    Severity::Warn
                },
            );
        }
    }
}

fn log_review(state: &AppState, session_id: &str, review: &InputReview) {
    state.diagnostics.record(
        LogLevel::Warn,
        "iristty_core::guardrail",
        if review.severity == Severity::Block {
            "guardrail.blocked"
        } else {
            "guardrail.warned"
        },
        Some(session_id),
        None,
        "Terminal input requires a safety decision",
        None,
        json!({ "severity": review.severity, "findings": review.findings }),
    );
}

fn log_sanitized(state: &AppState, session_id: &str, findings: &[Finding]) {
    state.diagnostics.record(
        LogLevel::Info,
        "iristty_core::guardrail",
        "paste.sanitized",
        Some(session_id),
        None,
        "Sanitized terminal input sent after confirmation",
        None,
        json!({ "findings": findings }),
    );
}

pub(super) fn write(
    state: &AppState,
    session_id: &str,
    payload: Vec<u8>,
    paste: bool,
    bracketed: bool,
) -> Result<InputOutcome, String> {
    let payload = Zeroizing::new(payload);
    let input =
        std::str::from_utf8(&payload).map_err(|_| "terminal input must be UTF-8".to_string())?;
    let handle = transport(state, session_id)?;
    if !paste && terminal_report(input) {
        return handle
            .write_bytes(payload.to_vec())
            .map(|()| InputOutcome::Sent)
            .map_err(|error| error.to_string());
    }
    let mut inputs = state
        .guarded_inputs
        .lock()
        .map_err(|_| "input guard lock poisoned".to_string())?;
    if !state
        .sessions
        .lock()
        .map_err(|_| "session map lock poisoned".to_string())?
        .contains_key(session_id)
    {
        return Err("session is no longer available".to_string());
    }
    let guard = inputs.entry(session_id.to_string()).or_default();
    if guard.pending.is_some() {
        return Err("finish the current input review before sending more input".to_string());
    }
    let incoming = if paste {
        assess(input, false)
    } else {
        sanitize(if keyboard_sequence(input) { "" } else { input })
    };
    let safe = Zeroizing::new(if !paste && keyboard_sequence(input) {
        input.to_string()
    } else {
        incoming.sanitized.replace('\n', "\r")
    });
    let mut next_line = guard.line.clone();
    let mut candidate = if paste && bracketed {
        next_line.insert_literal(&incoming.sanitized);
        Zeroizing::new(String::new())
    } else {
        next_line.apply(&safe)
    };
    let submitting = !candidate.is_empty();
    candidate.push_str(&next_line.text);
    let mut assessment = if paste {
        incoming.clone()
    } else {
        assess(&candidate, false)
    };
    if paste {
        // Keep clipboard previews authoritative without missing a dangerous
        // command assembled from an already typed prefix and this paste.
        let contextual = assess(&candidate, false);
        if let Some(severity) = contextual.severity {
            for finding in &contextual.findings {
                assessment.add(*finding, severity);
            }
        }
    }
    if !paste && !submitting && !incoming.needs_sanitization() {
        assessment.findings.clear();
        assessment.severity = None;
    }
    for finding in &incoming.findings {
        assessment.add(*finding, Severity::Warn);
    }
    if (paste || input.len() > 1) && safe.contains(['\r', '\n']) {
        assessment.add(Finding::MultilinePaste, Severity::Warn);
    }
    if (paste || submitting) && (guard.line.uncertain || next_line.uncertain) {
        assessment.add(Finding::UntrackedInput, Severity::Warn);
    }
    apply_hook(
        &mut assessment,
        state.guardrail_hook.evaluate_input(
            handle.host_label(),
            handle.environment_tag(),
            &candidate,
        ),
    );
    assessment.production(handle.environment_tag() == Some("production"));
    let mut bytes = Zeroizing::new(safe.as_bytes().to_vec());
    if paste && bracketed && !bytes.is_empty() {
        let mut wrapped = Zeroizing::new(b"\x1b[200~".to_vec());
        wrapped.extend_from_slice(&bytes);
        wrapped.extend_from_slice(b"\x1b[201~");
        bytes = wrapped;
    }
    if let Some(severity) = assessment.severity {
        let review = InputReview {
            id: NEXT_REVIEW.fetch_add(1, Ordering::Relaxed).to_string(),
            host: handle.host_label().to_string(),
            original_preview: visible_preview(if paste || assessment.needs_sanitization() {
                input
            } else {
                &candidate
            }),
            sanitized_preview: visible_preview(&assessment.sanitized),
            severity,
            findings: assessment.findings.clone(),
            requires_sanitization: assessment.needs_sanitization(),
            has_sendable_input: !bytes.is_empty(),
        };
        log_review(state, session_id, &review);
        guard.pending = Some(PendingInput {
            review: review.clone(),
            payload: bytes,
            candidate,
            next_line,
        });
        return Ok(InputOutcome::Review { review });
    }
    if let Err(error) = handle.write_bytes(bytes.to_vec()) {
        guard.line.uncertain = true;
        return Err(error.to_string());
    }
    guard.line = next_line;
    Ok(InputOutcome::Sent)
}

pub(super) fn resolve(
    state: &AppState,
    session_id: &str,
    review_id: &str,
    cancel: bool,
    confirmed_host: &str,
    apply_sanitization: bool,
) -> Result<(), String> {
    let handle = transport(state, session_id)?;
    let mut inputs = state
        .guarded_inputs
        .lock()
        .map_err(|_| "input guard lock poisoned".to_string())?;
    let guard = inputs
        .get_mut(session_id)
        .ok_or_else(|| "input review expired".to_string())?;
    if cancel && guard.pending.is_none() {
        return Ok(());
    }
    let pending = guard
        .pending
        .as_ref()
        .filter(|pending| pending.review.id == review_id)
        .ok_or_else(|| "input review expired or already used".to_string())?;
    if cancel {
        guard.pending = None;
        return Ok(());
    }
    if pending.review.severity == Severity::Block {
        return Err("this input is blocked; cancel the review and edit the command".to_string());
    }
    if pending.review.severity == Severity::ConfirmHost && confirmed_host != handle.host_label() {
        return Err("the destination confirmation does not match".to_string());
    }
    if pending.review.requires_sanitization && !apply_sanitization {
        return Err("apply sanitization before sending this input".to_string());
    }
    if pending.payload.is_empty() {
        return Err("sanitization left no input to send; cancel this review".to_string());
    }
    let mut policy = assess(
        &pending.candidate,
        handle.environment_tag() == Some("production"),
    );
    apply_hook(
        &mut policy,
        state.guardrail_hook.evaluate_input(
            handle.host_label(),
            handle.environment_tag(),
            &pending.candidate,
        ),
    );
    policy.production(handle.environment_tag() == Some("production"));
    if policy.severity == Some(Severity::Block) {
        let mut blocked = pending.review.clone();
        blocked.severity = Severity::Block;
        if !blocked.findings.contains(&Finding::ExtensionPolicy) {
            blocked.findings.push(Finding::ExtensionPolicy);
        }
        log_review(state, session_id, &blocked);
        return Err("input is now blocked by the current policy; cancel the review".to_string());
    }
    if policy.severity == Some(Severity::ConfirmHost) && confirmed_host != handle.host_label() {
        return Err("the current policy requires destination confirmation".to_string());
    }
    // Consume before writing: an ambiguous transport failure must not replay input.
    let pending = guard
        .pending
        .take()
        .ok_or_else(|| "input review expired".to_string())?;
    if let Err(error) = handle.write_bytes(pending.payload.to_vec()) {
        guard.line.uncertain = true;
        return Err(error.to_string());
    }
    guard.line = pending.next_line;
    if pending.review.requires_sanitization {
        log_sanitized(state, session_id, &pending.review.findings);
    }
    Ok(())
}
