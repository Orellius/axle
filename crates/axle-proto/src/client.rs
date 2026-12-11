//! Blocking Unix-socket JSON-RPC client for the Axle agent.

use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::paths;
use crate::rpc::{write_line, Request, Response, RpcError};

// ---------- client ----------

#[derive(Debug)]
pub enum ClientError {
    /// Could not reach the agent (not running, wrong socket).
    Connect(std::io::Error),
    /// The connection was dead before the request went out (the agent restarted): nothing
    /// reached the agent, so any method may be retried on a new connection.
    NotSent(std::io::Error),
    Io(std::io::Error),
    Protocol(String),
    Rpc(RpcError),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Connect(e) => write!(
                f,
                "cannot reach the axle agent: {e} (is it installed? try `axle doctor`)"
            ),
            ClientError::NotSent(e) => write!(
                f,
                "the agent connection was closed before the request was sent: {e}"
            ),
            ClientError::Io(e) => write!(f, "socket error: {e}"),
            ClientError::Protocol(m) => write!(f, "protocol error: {m}"),
            ClientError::Rpc(e) => write!(f, "{} (code {})", e.message, e.code),
        }
    }
}

impl std::error::Error for ClientError {}

pub struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
    session_cap: Option<String>,
}

impl Client {
    pub fn connect(path: &Path, timeout: Duration) -> Result<Client, ClientError> {
        let s = UnixStream::connect(path).map_err(ClientError::Connect)?;
        s.set_read_timeout(Some(timeout)).map_err(ClientError::Io)?;
        s.set_write_timeout(Some(timeout)).map_err(ClientError::Io)?;
        let writer = s.try_clone().map_err(ClientError::Io)?;
        let cap_path = paths::session_cap_for_socket(path);
        let session_cap = std::fs::read_to_string(&cap_path)
            .ok()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        Ok(Client {
            reader: BufReader::new(s),
            writer,
            next_id: 1,
            session_cap,
        })
    }

    /// The agent closed its end (it restarted): a non-blocking peek reads end-of-file. Nothing
    /// is buffered between requests, so any byte or EOF here means the connection is stale.
    fn peer_closed(&self) -> bool {
        use std::os::unix::io::AsRawFd;
        extern "C" {
            fn recv(fd: i32, buf: *mut u8, len: usize, flags: i32) -> isize;
        }
        const MSG_PEEK: i32 = 0x2;
        const MSG_DONTWAIT: i32 = 0x80; // macOS
        if !self.reader.buffer().is_empty() {
            return true;
        }
        let mut b = [0u8; 1];
        let n = unsafe {
            recv(
                self.reader.get_ref().as_raw_fd(),
                b.as_mut_ptr(),
                1,
                MSG_PEEK | MSG_DONTWAIT,
            )
        };
        n >= 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::WouldBlock
    }

    /// 120 s: an act can wait on Axle's grant prompt (at most 90 s) and on its own waits.
    pub fn connect_default() -> Result<Client, ClientError> {
        Client::connect(&paths::socket(), Duration::from_secs(120))
    }

    pub fn call<P: Serialize, R: DeserializeOwned>(
        &mut self,
        method: &str,
        params: &P,
    ) -> Result<R, ClientError> {
        let id = self.next_id;
        self.next_id += 1;
        let params = serde_json::to_value(params).map_err(|e| ClientError::Protocol(e.to_string()))?;
        let req = Request {
            jsonrpc: "2.0".into(),
            id,
            method: method.into(),
            params,
            session_cap: self.session_cap.clone(),
        };
        if self.peer_closed() {
            return Err(ClientError::NotSent(std::io::Error::from(
                std::io::ErrorKind::ConnectionReset,
            )));
        }
        write_line(&mut self.writer, &req).map_err(ClientError::NotSent)?;
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).map_err(ClientError::Io)?;
        if n == 0 {
            return Err(ClientError::Protocol("agent closed the connection".into()));
        }
        let resp: Response = serde_json::from_str(&line)
            .map_err(|e| ClientError::Protocol(format!("bad response: {e}")))?;
        if resp.id != id {
            return Err(ClientError::Protocol(format!(
                "response id {} for request {id}",
                resp.id
            )));
        }
        if let Some(e) = resp.error {
            return Err(ClientError::Rpc(e));
        }
        let v = resp
            .result
            .ok_or_else(|| ClientError::Protocol("response has neither result nor error".into()))?;
        serde_json::from_value(v).map_err(|e| ClientError::Protocol(format!("bad result: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::time::Duration;

    use serde_json::Value;

    use crate::*;

    #[test]
    fn request_roundtrip() {
        let p = TreeParams {
            target: "fixture-app".into(),
            window: WindowSel::default(),
            max_nodes: None,
            max_depth: Some(3),
            settle: None,
        };
        let req = Request {
            jsonrpc: "2.0".into(),
            id: 7,
            method: method::TREE.into(),
            params: serde_json::to_value(&p).unwrap(),
            session_cap: None,
        };
        let s = serde_json::to_string(&req).unwrap();
        assert!(!s.contains('\n'));
        let back: Request = serde_json::from_str(&s).unwrap();
        assert_eq!(serde_json::from_value::<TreeParams>(back.params).unwrap(), p);
    }

    #[test]
    fn error_response_shape() {
        let r = Response::err(
            3,
            codes::RESOLVE,
            "stale",
            Some(serde_json::json!({"kind":"stale","index":4})),
        );
        let v: Value = serde_json::to_value(&r).unwrap();
        assert_eq!(v["error"]["code"], 4);
        assert!(v.get("result").is_none());
    }

    #[test]
    fn client_against_a_fake_agent() {
        let dir = std::env::temp_dir().join(format!("axle-proto-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("t.sock");
        let _ = std::fs::remove_file(&sock);
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let t = std::thread::spawn(move || {
            let (s, _) = listener.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut w = s;
            for _ in 0..2 {
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                let req: Request = serde_json::from_str(&line).unwrap();
                let resp = if req.method == method::HELLO {
                    let h = Hello {
                        protocol: PROTOCOL_VERSION,
                        agent_version: "t".into(),
                        pid: 1,
                        exe: "x".into(),
                        grants: Grants {
                            accessibility: true,
                            screen_recording: false,
                        },
                    };
                    Response::ok(req.id, serde_json::to_value(h).unwrap())
                } else {
                    Response::err(req.id, codes::METHOD_NOT_FOUND, "no", None)
                };
                write_line(&mut w, &resp).unwrap();
            }
        });
        let mut c = Client::connect(&sock, Duration::from_secs(5)).unwrap();
        let h: Hello = c.call(method::HELLO, &serde_json::json!({})).unwrap();
        assert_eq!(h.protocol, PROTOCOL_VERSION);
        match c.call::<_, Value>("nope", &serde_json::json!({})) {
            Err(ClientError::Rpc(e)) => assert_eq!(e.code, codes::METHOD_NOT_FOUND),
            other => panic!("{other:?}"),
        }
        t.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn step_result_verification_roundtrip_and_backward_compat() {
        // Legacy payload without `verification` deserializes with `verification: None`.
        let legacy = serde_json::json!({
            "op": "press",
            "ok": true,
            "method": "ax_press",
            "index": 3,
            "ms": 12
        });
        let parsed: StepResult = serde_json::from_value(legacy).unwrap();
        assert_eq!(parsed.verification, None);
        let re_encoded = serde_json::to_string(&parsed).unwrap();
        assert!(
            !re_encoded.contains("verification"),
            "None verification must be omitted: {re_encoded}"
        );

        // Populated verification round-trips cleanly with snake_case status.
        let verified = StepResult {
            op: "press".into(),
            ok: true,
            method: Some("ax_press".into()),
            index: Some(3),
            resolved: None,
            note: String::new(),
            text: None,
            error: None,
            verification: Some(StepVerification {
                status: VerificationStatus::SuspectedNoop,
                reason: "press produced zero AX diff and zero pixel delta".into(),
                hint: Some("Retry with front: true.".into()),
                next_call: Some(NextCall::new(
                    "act",
                    serde_json::json!({"steps": [{"op": "press", "index": 3, "front": true}]}),
                )),
            }),
            ms: 15,
        };
        let wire = serde_json::to_string(&verified).unwrap();
        assert!(wire.contains("\"status\":\"suspected_noop\""), "{wire}");
        let back: StepResult = serde_json::from_str(&wire).unwrap();
        assert_eq!(back, verified);
    }

    #[test]
    fn step_wait_for_change_roundtrips_all_watch_kinds() {
        let steps = vec![
            Step::WaitForChange {
                watch: WatchKind::TextAppear { text: "Done".into() },
                timeout_ms: Some(15_000),
            },
            Step::WaitForChange {
                watch: WatchKind::TextDisappear {
                    text: "Building...".into(),
                },
                timeout_ms: None,
            },
            Step::WaitForChange {
                watch: WatchKind::PixelsIdle { quiet_ms: 500 },
                timeout_ms: Some(30_000),
            },
            Step::WaitForChange {
                watch: WatchKind::PixelsChanged { min_area_ratio: 0.05 },
                timeout_ms: Some(10_000),
            },
            Step::WaitForChange {
                watch: WatchKind::AxChanged,
                timeout_ms: Some(5_000),
            },
        ];
        for step in steps {
            assert_eq!(step.op(), "wait_for_change");
            let wire = serde_json::to_string(&step).unwrap();
            assert!(wire.contains("\"op\":\"wait_for_change\""), "{wire}");
            let back: Step = serde_json::from_str(&wire).unwrap();
            assert_eq!(back, step);
        }
    }
}
