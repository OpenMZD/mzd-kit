// SPDX-License-Identifier: GPL-3.0-or-later
//! Built-in `127.0.0.1` HTTP server (`tiny_http`) for the Stock Opera `mzd-oem-prompt.js` UI.

use super::{PromptState, SessionLifecycle};
use crate::sys::{
    check_battery_voltage, is_dir_non_symlink, is_regular_non_symlink, is_reverse_engaged,
};
use mzd_boot_layout::recovery::{RECOVERY_DIR_NAME, RECOVERY_JOURNAL_FILE};
use std::fs;
use std::sync::{Arc, Mutex};
use std::thread;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

const PROMPT_JS: &str = include_str!("../../../../usb-bootstrapper/mzd-oem-prompt.js");

pub(super) fn spawn_http_server(
    server: Arc<Server>,
    state: Arc<Mutex<PromptState>>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        for req in server.incoming_requests() {
            handle_request(req, &state);
        }
    })
}

fn handle_request(req: Request, state: &Arc<Mutex<PromptState>>) {
    if *req.method() != Method::Get {
        respond_json(req, 400, r#"{"ok":false,"error":"bad_method"}"#);
        return;
    }

    let url = req.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    let (mut q_tok, mut q_act, mut q_mov) = ("", "", "0");
    for kv in query.split('&') {
        if let Some(v) = kv.strip_prefix("t=") {
            q_tok = v;
        } else if let Some(v) = kv.strip_prefix("a=") {
            q_act = v;
        } else if let Some(v) = kv.strip_prefix("m=") {
            q_mov = v;
        }
    }

    let Ok(mut st) = state.lock() else {
        respond_json(req, 500, r#"{"ok":false,"error":"internal"}"#);
        return;
    };
    if q_tok != st.token {
        respond_json(req, 403, r#"{"ok":false,"error":"unauthorized"}"#);
        return;
    }

    match path {
        "/prompt.js" => {
            st.js_fetched = true;
            let body = format!("window.__mzdBootPromptCfg = {};\n{PROMPT_JS}", st.cfg_json);
            respond_with(req, 200, "application/javascript", body);
        }
        "/ping" => {
            let usb_ok = is_dir_non_symlink(&st.usb_dir)
                && (st.choice.is_some()
                    || is_regular_non_symlink(&st.usb_dir.join("cmu-boot.toml"))
                    || is_regular_non_symlink(
                        &st.usb_dir
                            .join(RECOVERY_DIR_NAME)
                            .join(RECOVERY_JOURNAL_FILE),
                    ));
            let rebooting = st.lifecycle == SessionLifecycle::Rebooting;
            let alive = st.lifecycle != SessionLifecycle::Closed && (rebooting || usb_ok);
            let mut obj = serde_json::json!({ "ok": true, "alive": alive, "rebooting": rebooting });
            let prog_path = st.work_dir.join("progress.json");
            if is_regular_non_symlink(&prog_path)
                && let Ok(text) = fs::read_to_string(&prog_path)
                && let Ok(val) = serde_json::from_str::<serde_json::Value>(text.trim())
            {
                obj["progress"] = val;
            }
            if let Some(err) = &st.error {
                obj["status"] = serde_json::json!("error");
                obj["error"] = serde_json::to_value(err).unwrap_or_default();
                st.error_ack = true;
            }
            respond_json(req, 200, &obj.to_string());
        }
        "/choose" => {
            if q_mov != "0" && q_mov != "1" {
                respond_json(req, 400, r#"{"ok":false,"error":"bad_motion"}"#);
                return;
            }
            let (code, body) = evaluate_choose(&mut st, q_act, q_mov == "1");
            respond_json(req, code, &body);
        }
        _ => respond_json(req, 404, r#"{"ok":false,"error":"not_found"}"#),
    }
}

fn evaluate_choose(st: &mut PromptState, act: &str, moving: bool) -> (u16, String) {
    if !matches!(act, "cancel" | "try" | "install" | "resume") {
        return (400, r#"{"ok":false,"error":"bad_action"}"#.into());
    }
    if matches!(act, "install" | "resume") && !st.allow_install {
        return (
            400,
            r#"{"ok":false,"error":"install_not_supported"}"#.into(),
        );
    }
    if let Some(latched) = &st.choice {
        return (200, format!(r#"{{"ok":true,"choice":"{latched}"}}"#));
    }
    if act != "cancel" {
        if moving {
            let msg = if act == "try" {
                "Stop the car and shift into Park before starting."
            } else {
                "Stop the car and shift into Park before continuing."
            };
            return (
                200,
                format!(r#"{{"ok":false,"title":"Vehicle must be parked","message":"{msg}"}}"#),
            );
        }
        if is_reverse_engaged(None, &st.root, st.rev_fail_closed) {
            let (title, msg) = if act == "try" {
                ("Cannot start", "Shift out of Reverse and try again.")
            } else {
                (
                    "Cannot continue",
                    "Shift out of Reverse and into Park before continuing.",
                )
            };
            return (
                200,
                format!(r#"{{"ok":false,"title":"{title}","message":"{msg}"}}"#),
            );
        }
        if act != "try" && check_battery_voltage(None, &st.root).is_err() {
            return (
                200,
                r#"{"ok":false,"title":"Battery voltage too low","message":"Start the engine and try again."}"#
                    .into(),
            );
        }
    }
    st.choice = Some(act.to_string());
    (200, format!(r#"{{"ok":true,"choice":"{act}"}}"#))
}

fn respond_json(req: Request, code: u16, body: &str) {
    respond_with(req, code, "application/json", body.to_string());
}

fn respond_with(req: Request, code: u16, ctype: &str, body: String) {
    let mut resp = Response::from_string(body).with_status_code(StatusCode(code));
    for (k, v) in [
        ("Content-Type", ctype),
        ("Access-Control-Allow-Origin", "*"),
        ("Cache-Control", "no-store"),
    ] {
        if let Ok(hdr) = Header::from_bytes(k.as_bytes(), v.as_bytes()) {
            resp.add_header(hdr);
        }
    }
    let _ = req.respond(resp);
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context, Result};
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpStream};

    fn http_get(port: u16, path: &str) -> Result<String> {
        let mut s = TcpStream::connect(("127.0.0.1", port))?;
        write!(
            s,
            "GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
        )?;
        let mut out = String::new();
        s.read_to_string(&mut out)?;
        Ok(out)
    }

    #[test]
    fn tiny_http_server_enforces_csrf_guards_allow_install_and_latch() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("mzd-bs-http-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (rev_dir, ps_dir) = (
            dir.join("sys/class/gpio/Reverse"),
            dir.join("sys/class/power_supply/bat0"),
        );
        fs::create_dir_all(&rev_dir)?;
        fs::create_dir_all(&ps_dir)?;
        fs::write(rev_dir.join("active_low"), "1\n")?;
        fs::write(rev_dir.join("value"), "1\n")?;
        fs::write(ps_dir.join("voltage_now"), "10500000\n")?;
        fs::write(dir.join("cmu-boot.toml"), "schema = 1\n")?;

        let server = Arc::new(
            Server::http(("127.0.0.1", 0)).map_err(|e| anyhow::anyhow!("bind tiny_http: {e}"))?,
        );
        let port = server.server_addr().to_ip().context("server ip")?.port();
        let tok = "0123456789abcdef0123456789abcdef".to_string();
        let state = Arc::new(Mutex::new(PromptState {
            token: tok.clone(),
            cfg_json: format!(r#"{{"token":"{tok}","port":{port},"osName":"TestOS"}}"#),
            usb_dir: dir.clone(),
            work_dir: dir.clone(),
            root: dir.clone(),
            allow_install: false,
            rev_fail_closed: true,
            js_fetched: false,
            lifecycle: SessionLifecycle::Active,
            choice: None,
            error: None,
            error_ack: false,
        }));
        let handle = spawn_http_server(Arc::clone(&server), Arc::clone(&state));

        assert!(http_get(port, "/ping?t=bad")?.contains("403 Forbidden"));
        let js = http_get(port, &format!("/prompt.js?t={tok}"))?;
        assert!(js.contains("window.__mzdBootPromptCfg") && js.contains("Dialog3Ctrl"));
        assert!(state.lock().is_ok_and(|s| s.js_fetched));

        // When allow_install == false, /choose?a=install fails closed with 400.
        assert!(
            http_get(port, &format!("/choose?t={tok}&a=install&m=0"))?.contains("400 Bad Request")
        );

        // Enable allow_install and verify motion, battery, Reverse, and latch guards.
        if let Ok(mut st) = state.lock() {
            st.allow_install = true;
        }
        assert!(
            http_get(port, &format!("/choose?t={tok}&a=try&m=1"))?
                .contains("Vehicle must be parked")
        );
        assert!(
            http_get(port, &format!("/choose?t={tok}&a=install&m=0"))?
                .contains("Battery voltage too low")
        );

        fs::write(ps_dir.join("voltage_now"), "12200000\n")?;
        fs::write(rev_dir.join("value"), "0\n")?;
        assert!(
            http_get(port, &format!("/choose?t={tok}&a=install&m=0"))?
                .contains("Shift out of Reverse")
        );

        fs::write(rev_dir.join("value"), "1\n")?;
        assert!(
            http_get(port, &format!("/choose?t={tok}&a=install&m=0"))?
                .contains(r#""choice":"install""#)
        );
        assert!(
            http_get(port, &format!("/choose?t={tok}&a=cancel&m=0"))?
                .contains(r#""choice":"install""#)
        );

        // Malformed/oversized input handled cleanly by tiny_http without stalling or crashing.
        for _ in 0..3 {
            let mut bad = TcpStream::connect(("127.0.0.1", port))?;
            let _ = bad.write_all(&vec![b'A'; 12_000]);
            let _ = bad.shutdown(Shutdown::Write);
            let mut sink = Vec::new();
            let _ = bad.read_to_end(&mut sink);
        }
        // Server remains healthy and responsive after malformed connections.
        assert!(http_get(port, &format!("/ping?t={tok}"))?.contains(r#""alive":true"#));

        server.unblock();
        let _ = handle.join();
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
