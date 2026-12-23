//! Kip's Doctor, relayed. Kip on the Mac checks the health of everything it runs there and
//! hands its report to planloopd (`PUT /v1/doctor`, from the socket or an admin device), so
//! Kip on iPhone and iPad can show the same report (`GET /v1/doctor`) and ask the Mac to run a
//! fix the report offers to other devices (`POST /v1/doctor/fixes`). planloopd never runs a
//! fix itself: it passes the request on as a `doctor.fix` event, and the Mac answers by
//! sending its next report with the request in `handled`.
//!
//! The report is the Mac's own words; planloopd only checks its size and shape, keeps the
//! latest one in memory, and checks a requested fix against it.

use crate::devices::Caller;
use crate::engine::{ApiError, Engine};
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};

/// A report is a few dozen short lines; anything bigger is refused.
pub const MAX_REPORT_BYTES: usize = 64 * 1024;
/// Fix requests waiting for the Mac at once. Older ones are dropped.
const MAX_PENDING: usize = 16;
/// A request the Mac hasn't picked up in this long is dropped (the Mac may be asleep).
const PENDING_TTL_SECS: u64 = 15 * 60;

#[derive(Debug, Default)]
pub struct DoctorBoard {
    report: Option<Value>,
    received_at: Option<u64>,
    pending: Vec<Pending>,
}

#[derive(Debug, Clone)]
struct Pending {
    id: String,
    fix: String,
    at: u64,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Only the Mac that runs Kip (the socket, or its admin device) may send the report.
fn require_mac(caller: Option<&Caller>) -> Result<(), ApiError> {
    match caller {
        None => Ok(()),
        Some(c) if c.admin => Ok(()),
        Some(_) => Err(ApiError::new(
            403,
            "only Kip on the Mac that runs your agent sends its health report",
        )),
    }
}

/// The fix ids a report offers to other devices: `fix.remote == true`.
fn remote_fixes(report: &Value) -> Vec<String> {
    report["checks"]
        .as_array()
        .map(|checks| {
            checks
                .iter()
                .filter_map(|c| {
                    let fix = &c["fix"];
                    if fix["remote"].as_bool() != Some(true) {
                        return None;
                    }
                    let action = fix["action"].as_str()?;
                    Some(match fix["target"].as_str().filter(|t| !t.is_empty()) {
                        Some(t) => format!("{action}:{t}"),
                        None => action.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

impl DoctorBoard {
    fn prune(&mut self, at: u64) {
        self.pending
            .retain(|p| at.saturating_sub(p.at) <= PENDING_TTL_SECS);
    }

    fn snapshot(&self) -> Value {
        json!({
            "report": self.report,
            "received_at": self.received_at,
            "pending": self.pending.iter().map(|p| json!({"id": p.id, "fix": p.fix})).collect::<Vec<_>>(),
        })
    }

    /// Stores the Mac's report and drops the requests it says it handled.
    pub fn put(&mut self, body: &Value, at: u64) -> Result<Value, ApiError> {
        let report = &body["report"];
        if !report.is_object() || !report["checks"].is_array() {
            return Err(ApiError::new(400, "`report` with `checks` is required"));
        }
        let size = serde_json::to_vec(report)
            .map(|v| v.len())
            .unwrap_or(usize::MAX);
        if size > MAX_REPORT_BYTES {
            return Err(ApiError::new(413, "the report is too large"));
        }
        let handled: Vec<&str> = body["handled"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        self.pending.retain(|p| !handled.contains(&p.id.as_str()));
        self.report = Some(report.clone());
        self.received_at = Some(at);
        self.prune(at);
        Ok(self.snapshot())
    }

    pub fn get(&mut self, at: u64) -> Value {
        self.prune(at);
        self.snapshot()
    }

    /// Queues a fix the latest report offers to other devices. Asking again for one already
    /// waiting returns the same request.
    pub fn request(&mut self, fix: &str, at: u64) -> Result<(String, bool), ApiError> {
        let Some(report) = &self.report else {
            return Err(ApiError::new(
                409,
                "your Mac hasn't checked on Kip yet; open Kip on your Mac",
            ));
        };
        if !remote_fixes(report).iter().any(|f| f == fix) {
            return Err(ApiError::new(
                409,
                "that fix isn't offered right now; check again on your Mac",
            ));
        }
        self.prune(at);
        if let Some(p) = self.pending.iter().find(|p| p.fix == fix) {
            return Ok((p.id.clone(), false));
        }
        let id = crate::util::new_id("dfx_");
        self.pending.push(Pending {
            id: id.clone(),
            fix: fix.to_string(),
            at,
        });
        if self.pending.len() > MAX_PENDING {
            let extra = self.pending.len() - MAX_PENDING;
            self.pending.drain(..extra);
        }
        Ok((id, true))
    }
}

impl Engine {
    fn doctor_board(&self) -> std::sync::MutexGuard<'_, DoctorBoard> {
        self.doctor.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `GET /v1/doctor`: any paired device.
    pub fn doctor(&self) -> Value {
        self.doctor_board().get(now())
    }

    /// `PUT /v1/doctor`: `{"report": {...}, "handled": ["dfx_…"]}`, from the Mac only.
    pub fn set_doctor(&self, caller: Option<&Caller>, body: &Value) -> Result<Value, ApiError> {
        require_mac(caller)?;
        let snapshot = self.doctor_board().put(body, now())?;
        self.emit(
            "",
            "",
            json!({"type": "doctor", "doctor": snapshot["report"]}),
        );
        Ok(snapshot)
    }

    /// `POST /v1/doctor/fixes`: `{"fix": "restart_services"}`, from any paired device.
    pub fn request_doctor_fix(&self, body: &Value) -> Result<Value, ApiError> {
        let fix = body["fix"]
            .as_str()
            .filter(|f| !f.is_empty() && f.len() <= 128)
            .ok_or_else(|| ApiError::new(400, "`fix` (string) is required"))?;
        let (id, new) = self.doctor_board().request(fix, now())?;
        if new {
            self.emit("", "", json!({"type": "doctor.fix", "id": id, "fix": fix}));
        }
        Ok(json!({"id": id, "fix": fix}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(remote: bool) -> Value {
        json!({
            "checks": [
                {"id": "assistant", "title": "Assistant", "status": "ok", "summary": "Running"},
                {"id": "memory", "title": "Memory", "status": "problem", "summary": "Isn't running",
                 "fix": {"action": "restart_services", "label": "Restart", "remote": remote}},
                {"id": "agent.claude", "title": "Claude", "status": "notice", "summary": "Needs you to sign in",
                 "fix": {"action": "sign_in_agent", "label": "Sign In", "target": "claude", "remote": false}},
            ],
            "checked_at": "2026-12-22T19:00:00Z"
        })
    }

    #[test]
    fn only_the_mac_sends_the_report() {
        assert!(require_mac(None).is_ok());
        assert!(require_mac(Some(&Caller {
            id: "dev_mac".into(),
            admin: true,
            person: crate::people::OWNER.into(),
        }))
        .is_ok());
        let phone = Caller {
            id: "dev_phone".into(),
            admin: false,
            person: crate::people::OWNER.into(),
        };
        assert_eq!(require_mac(Some(&phone)).unwrap_err().0, 403);
    }

    #[test]
    fn a_report_needs_checks_and_a_sane_size() {
        let mut board = DoctorBoard::default();
        assert_eq!(board.put(&json!({}), 1).unwrap_err().0, 400);
        assert_eq!(
            board
                .put(&json!({"report": {"checks": 3}}), 1)
                .unwrap_err()
                .0,
            400
        );
        let huge = "x".repeat(MAX_REPORT_BYTES);
        let big = json!({"report": {"checks": [{"id": huge}]}});
        assert_eq!(board.put(&big, 1).unwrap_err().0, 413);
        let ok = board.put(&json!({"report": report(true)}), 1).unwrap();
        assert_eq!(ok["report"]["checks"][0]["id"], "assistant");
        assert_eq!(ok["received_at"], 1);
    }

    #[test]
    fn devices_ask_only_for_fixes_the_report_offers_them() {
        let mut board = DoctorBoard::default();
        assert_eq!(
            board.request("restart_services", 1).unwrap_err().0,
            409,
            "no report yet"
        );
        board.put(&json!({"report": report(false)}), 1).unwrap();
        assert_eq!(
            board.request("restart_services", 2).unwrap_err().0,
            409,
            "not marked remote"
        );
        board.put(&json!({"report": report(true)}), 3).unwrap();
        assert_eq!(
            board.request("sign_in_agent:claude", 4).unwrap_err().0,
            409,
            "signing in is for the Mac"
        );
        assert_eq!(board.request("rm -rf", 4).unwrap_err().0, 409);
        let (id, new) = board.request("restart_services", 5).unwrap();
        assert!(new && id.starts_with("dfx_"));
        let (again, new) = board.request("restart_services", 6).unwrap();
        assert_eq!(again, id);
        assert!(!new, "asking twice doesn't queue it twice");
        assert_eq!(board.get(7)["pending"][0]["fix"], "restart_services");
    }

    #[test]
    fn the_mac_clears_what_it_handled_and_old_requests_expire() {
        let mut board = DoctorBoard::default();
        board.put(&json!({"report": report(true)}), 1).unwrap();
        let (id, _) = board.request("restart_services", 2).unwrap();
        let after = board
            .put(&json!({"report": report(true), "handled": [id]}), 3)
            .unwrap();
        assert_eq!(after["pending"].as_array().unwrap().len(), 0);

        board.request("restart_services", 10).unwrap();
        assert_eq!(
            board.get(10 + PENDING_TTL_SECS)["pending"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            board.get(11 + PENDING_TTL_SECS)["pending"]
                .as_array()
                .unwrap()
                .len(),
            0,
            "a request the Mac never picked up goes away"
        );
    }

    #[test]
    fn remote_fixes_names_the_target() {
        let r = json!({"checks": [
            {"fix": {"action": "start_engine", "remote": true}},
            {"fix": {"action": "reinstall_agent", "target": "grok", "remote": true}},
            {"fix": {"action": "get_engine", "remote": false}},
            {"id": "no fix"}
        ]});
        assert_eq!(
            remote_fixes(&r),
            vec!["start_engine", "reinstall_agent:grok"]
        );
    }
}
