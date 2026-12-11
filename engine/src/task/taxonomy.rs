//! DAF Phase 3 (M7): the closed exception taxonomy applied to a job, and (M6) the one
//! progress text, both read from the task manifest.
//!
//! Every route of `exceptions.routes` gives its code a class of the taxonomy (02 §6; rule 7
//! checks the value): a code of the taxonomy is its own class, any other code names one in
//! `class`, else it counts as `UNKNOWN`.
//! `reason` tells codes of one class apart: an OTP rejected is not credentials rejected, an
//! error page is not a timeout. A `{kind}` in a reason is the kind of the challenge that was
//! answered (`otp`, `captcha`, `credentials` for a login, `session`; `answer` if not known).

use serde::Serialize;
use serde_json::Value;

use super::manifest::Manifest;
use super::rules::AMBIGUOUS_ANY;

/// What went wrong with a job, in the closed taxonomy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Exception {
    pub class: String,
    pub reason: String,
}

/// The kind word a reason's `{kind}` becomes.
fn kind_word(kind: Option<&str>) -> &'static str {
    match kind {
        Some("otp") => "otp",
        Some("captcha") => "captcha",
        Some("login" | "relogin") => "credentials",
        Some("session") => "session",
        _ => "answer",
    }
}

/// The class and reason of the error `code`; `challenge_kind` is the kind of the job's last
/// challenge. A code without a route is `UNKNOWN` (02 §6: "anything else").
pub fn classify(m: &Manifest, code: &str, challenge_kind: Option<&str>) -> Exception {
    let routes = &m.exceptions.routes;
    let route = routes.get(code).or_else(|| {
        code.starts_with("AMBIGUOUS_")
            .then(|| routes.get(AMBIGUOUS_ANY))
            .flatten()
    });
    let Some(route) = route else {
        return Exception {
            class: "UNKNOWN".to_owned(),
            reason: "unclassified".to_owned(),
        };
    };
    let own = super::rules::TAXONOMY.contains(&code) || code.starts_with("AMBIGUOUS_");
    let class = match &route.class {
        Some(class) => class.clone(),
        None if own => code.to_owned(),
        None => "UNKNOWN".to_owned(),
    };
    let reason = route
        .reason
        .clone()
        .unwrap_or_else(|| code.to_ascii_lowercase())
        .replace("{kind}", kind_word(challenge_kind));
    Exception { class, reason }
}

fn labels(m: &Manifest) -> Option<&serde_json::Map<String, Value>> {
    m.progress
        .as_ref()
        .and_then(|p| p.get("stageLabels"))
        .and_then(Value::as_object)
}

/// The progress text of a job in `run_state` (09 §2 `progress`), derived from the state only:
/// the label of the exact state, else of its kind (`running`, `waiting_input`,
/// `ended_external`), else the stage's `progressLabel` (running) or the route's user message
/// (ended). Put into the manifest's `template` at `{label}`.
pub fn progress(m: &Manifest, run_state: &str) -> String {
    let (head, tail) = run_state.split_once(':').unwrap_or((run_state, ""));
    let label = |key: &str| {
        labels(m)
            .and_then(|l| l.get(key))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let text = label(run_state)
        .or_else(|| match head {
            "running" => m.stages.get(tail).and_then(|s| s.progress_label.clone()),
            // The code's own message, else its class's (INTERVENTION_EXPIRED: INPUT_TIMEOUT's).
            "ended_external" => {
                let routes = &m.exceptions.routes;
                routes
                    .get(tail)
                    .and_then(|r| r.user_message.clone())
                    .or_else(|| {
                        routes
                            .get(&classify(m, tail, None).class)
                            .and_then(|r| r.user_message.clone())
                    })
            }
            _ => None,
        })
        .or_else(|| label(head))
        .unwrap_or_else(|| "In progress".to_owned());
    let template = m
        .progress
        .as_ref()
        .and_then(|p| p.get("template"))
        .and_then(Value::as_str)
        .unwrap_or("{label}");
    template.replace("{label}", &text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::courier;

    fn m() -> &'static Manifest {
        courier::load().expect("the courier manifest loads")
    }

    /// Each class of the task has a fixture (08 M7: "100% of fixtures classified as expected").
    #[test]
    fn every_code_is_classified_as_expected() {
        let expected = [
            ("NETWORK_TIMEOUT", None, "EXTERNAL_ERROR", "timeout"),
            ("NETWORK_CONNECT", None, "EXTERNAL_ERROR", "unreachable"),
            ("HTTP_5XX", None, "EXTERNAL_ERROR", "error_page"),
            ("RATE_LIMITED", None, "EXTERNAL_ERROR", "rate_limited"),
            ("SESSION_LOST", None, "SESSION_EXPIRED", "session_lost"),
            (
                "ADAPTER_TIMEOUT",
                None,
                "PROGRAM_DEFECT",
                "readiness_timeout",
            ),
            ("INTERNAL", None, "PROGRAM_DEFECT", "internal"),
            ("WORKER_LOST", None, "CONTROLLER_EXITED", "worker_lost"),
            (
                "QUEUE_WAIT_EXCEEDED",
                None,
                "CONTROLLER_START_FAILED",
                "no_worker",
            ),
            (
                "DELIVERY_LIMIT_EXCEEDED",
                None,
                "CONTROLLER_EXITED",
                "redelivered",
            ),
            ("BLOCKED", None, "EXTERNAL_REJECTION", "blocked"),
            (
                "AUTH_INVALID",
                None,
                "EXTERNAL_REJECTION",
                "credentials_rejected",
            ),
            ("AUTH_EXPIRED", None, "SESSION_EXPIRED", "login_expired"),
            ("PARSE_ERROR", None, "PROGRAM_DEFECT", "parsing"),
            ("SCHEMA_DRIFT", None, "PROGRAM_DEFECT", "changed_ui"),
            ("INTERVENTION_EXPIRED", None, "INPUT_TIMEOUT", "no_answer"),
            (
                "CHALLENGE_LIMIT_EXCEEDED",
                Some("otp"),
                "EXTERNAL_REJECTION",
                "otp_rejected",
            ),
            (
                "CHALLENGE_LIMIT_EXCEEDED",
                Some("captcha"),
                "EXTERNAL_REJECTION",
                "captcha_rejected",
            ),
            (
                "CHALLENGE_LIMIT_EXCEEDED",
                Some("login"),
                "EXTERNAL_REJECTION",
                "credentials_rejected",
            ),
            (
                "CHALLENGE_LIMIT_EXCEEDED",
                None,
                "EXTERNAL_REJECTION",
                "answer_rejected",
            ),
            (
                "AMBIGUOUS_LOOKUP",
                None,
                "AMBIGUOUS_LOOKUP",
                "intent_without_completion",
            ),
            (
                "AMBIGUOUS_DELIVERY",
                None,
                "AMBIGUOUS_DELIVERY",
                "intent_without_completion",
            ),
            (
                "INPUT_CHALLENGE_UNAVAILABLE",
                None,
                "INPUT_REJECTED",
                "challenge_unavailable",
            ),
            (
                "DELIVERY_UNCERTAIN",
                None,
                "DELIVERY_UNCERTAIN",
                "delivery_uncertain",
            ),
            ("UNKNOWN", None, "UNKNOWN", "unknown"),
            ("SOMETHING_NEW", None, "UNKNOWN", "unclassified"),
        ];
        for (code, kind, class, reason) in expected {
            assert_eq!(
                classify(m(), code, kind),
                Exception {
                    class: class.into(),
                    reason: reason.into()
                },
                "{code} ({kind:?})"
            );
        }
    }

    #[test]
    fn every_error_class_of_the_engine_has_a_class_of_the_taxonomy() {
        for class in crate::domain::ErrorClass::ALL {
            let code = serde_json::to_value(class).unwrap();
            let got = classify(m(), code.as_str().unwrap(), None);
            assert_ne!(got.reason, "unclassified", "{code}");
            if code != "UNKNOWN" {
                assert_ne!(got.class, "UNKNOWN", "{code} names no class in task.json");
            }
            assert!(
                super::super::rules::TAXONOMY.contains(&got.class.as_str())
                    || got.class.starts_with("AMBIGUOUS_"),
                "{code} -> {}",
                got.class
            );
        }
    }

    #[test]
    fn rejections_are_told_apart() {
        let otp = classify(m(), "CHALLENGE_LIMIT_EXCEEDED", Some("otp"));
        let login = classify(m(), "AUTH_INVALID", None);
        assert_eq!(otp.class, login.class);
        assert_ne!(otp, login, "an OTP rejected is not credentials rejected");
        assert_ne!(
            classify(m(), "HTTP_5XX", None),
            classify(m(), "NETWORK_TIMEOUT", None),
            "an external error page is not a timeout"
        );
    }

    #[test]
    fn progress_comes_from_the_state_only() {
        assert_eq!(progress(m(), "running:queue"), "Waiting for a worker");
        assert_eq!(progress(m(), "running:lookup"), "Looking up");
        assert_eq!(
            progress(m(), "waiting_input:lookup"),
            "Waiting for your answer"
        );
        assert_eq!(progress(m(), "complete"), "Done");
        assert_eq!(
            progress(m(), "ended_external:INTERVENTION_EXPIRED"),
            "Nobody answered in time. Refresh the lookup to try again."
        );
        assert_eq!(
            progress(m(), "ended_external:BLOCKED"),
            "The courier refused this lookup; it is not tried again."
        );
        assert_eq!(progress(m(), "ended_external:HTTP_5XX"), "Ended");
        assert_eq!(
            progress(m(), "agent_review_required"),
            "Stopped for review; nothing is sent again"
        );
        assert_eq!(progress(m(), "created"), "Received");
        assert_eq!(progress(m(), "cleared"), "Cleared");
    }
}
