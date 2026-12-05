//! Opt-in, reconnectable local control of the existing native window/engine.
//! Requests carry an endpoint instance identity and expiry. No network listener.
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const MAX_BYTES: u64 = 65_536;
pub const POLL_INTERVAL: Duration = Duration::from_millis(40);
pub const SUPPORTED_COMMANDS: &[&str] = &[
    "status",
    "record_start",
    "record_stop",
    "start",
    "pause",
    "step",
    "retry_camera",
    "set_config",
    "snapshot",
];

pub struct Mailbox {
    directory: PathBuf,
    instance: String,
    replies: BTreeMap<String, (u64, Value)>,
    next_poll: Instant,
}
fn now_ms() -> Result<u64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .map_err(|e| e.to_string())
}
fn atomic(path: &Path, value: &Value) -> Result<(), String> {
    let temp = path.with_extension("writing");
    fs::write(&temp, serde_json::to_vec(value).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    if let Err(err) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(err.to_string());
    }
    Ok(())
}
impl Mailbox {
    pub fn new(directory: PathBuf, instance: String, backend: &str) -> Result<Self, String> {
        if !directory.is_absolute()
            || instance.len() != 32
            || !instance.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("control directory must be absolute and control instance must be 32 hexadecimal characters".into());
        }
        fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))
                .map_err(|e| e.to_string())?;
        }
        let descriptor = directory.join("endpoint.json");
        if descriptor.exists() {
            let old: Value =
                serde_json::from_slice(&fs::read(&descriptor).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?;
            if old["instance"].as_str() != Some(instance.as_str()) {
                return Err("control directory belongs to another tracker instance; choose a fresh directory".into());
            }
        }
        atomic(
            &descriptor,
            &json!({
                "protocolVersion": 1,
                "instance": instance,
                "backend": backend,
                "processId": std::process::id(),
                "startedUtcMilliseconds": now_ms()?,
                "capabilities": [
                    "native-gui-control",
                    "per-take-finalization",
                    "owned-take-stop-v1"
                ],
                "commands": SUPPORTED_COMMANDS,
                "semantics": "Commands may queue native worker changes. Inspect recording state and the exact take finalization receipt; queued or inactive is not completion."
            }),
        )?;
        Ok(Self {
            directory,
            instance,
            replies: BTreeMap::new(),
            next_poll: Instant::now(),
        })
    }

    /// Throttled poll suitable for high-rate GUI repaint loops (at most once per 40 ms).
    pub fn poll(
        &mut self,
        execute: impl FnMut(&str, &Value) -> Result<Value, String>,
    ) -> Result<(), String> {
        let now = Instant::now();
        if now < self.next_poll {
            return Ok(());
        }
        self.next_poll = now + POLL_INTERVAL;
        self.poll_now(execute)
    }

    /// Unthrottled poll that scans the control directory immediately.
    pub fn poll_now(
        &mut self,
        mut execute: impl FnMut(&str, &Value) -> Result<Value, String>,
    ) -> Result<(), String> {
        let current = now_ms()?;
        self.replies.retain(|_, (expiry, _)| *expiry >= current);
        let mut requests: Vec<_> = fs::read_dir(&self.directory)
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    n.strip_suffix(".request.json").is_some_and(|id| {
                        id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
                    })
                })
            })
            .collect();
        requests.sort();
        for path in requests.into_iter().take(8) {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let id = name.trim_end_matches(".request.json");
            if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            let response_path = self.directory.join(format!("{id}.response.json"));
            if let Some((_, cached)) = self.replies.get(id) {
                atomic(&response_path, cached)?;
                let _ = fs::remove_file(&path);
                continue;
            }
            let outcome = (|| {
                if self.replies.len() >= 4096 {
                    return Err(
                        "control request history is full; wait for expired requests to clear"
                            .into(),
                    );
                }
                if fs::metadata(&path).map_err(|e| e.to_string())?.len() > MAX_BYTES {
                    return Err("request exceeds 64 KiB".into());
                }
                let req: Value =
                    serde_json::from_slice(&fs::read(&path).map_err(|e| e.to_string())?)
                        .map_err(|e| e.to_string())?;
                if req["id"].as_str() != Some(id)
                    || req["instance"].as_str() != Some(self.instance.as_str())
                {
                    return Err("request does not match this endpoint instance".into());
                }
                let expires = req["expiresUtcMilliseconds"]
                    .as_u64()
                    .ok_or("request expiry is required")?;
                let now = now_ms()?;
                if expires < now || expires > now.saturating_add(120_000) {
                    return Err("request expired or expiry exceeds two minutes".into());
                }
                let command = req["command"].as_str().ok_or("command is required")?;
                if !SUPPORTED_COMMANDS.contains(&command) {
                    return Err("unsupported recording-control command".into());
                }
                let args = req.get("args").cloned().unwrap_or_else(|| json!({}));
                if !args.is_object() {
                    return Err("args must be an object".into());
                }
                execute(command, &args)
            })();
            let response = match outcome {
                Ok(value) => json!({"id":id,"instance":self.instance,"ok":true,"result":value}),
                Err(error) => json!({"id":id,"instance":self.instance,"ok":false,"error":error}),
            };
            self.replies.insert(
                id.to_owned(),
                (current.saturating_add(120_000), response.clone()),
            );
            atomic(&response_path, &response)?;
            if let Err(error) = fs::remove_file(path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                return Err(error.to_string());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INSTANCE: &str = "0123456789abcdef0123456789abcdef";
    const OTHER_INSTANCE: &str = "fedcba9876543210fedcba9876543210";

    fn write_request(dir: &Path, id: &str, body: &Value) -> PathBuf {
        let req = dir.join(format!("{id}.request.json"));
        fs::write(&req, serde_json::to_vec(body).unwrap()).unwrap();
        req
    }

    #[test]
    fn endpoint_advertises_all_commands_and_rejects_instance_hijack() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("control");
        let _mailbox = Mailbox::new(dir.clone(), INSTANCE.into(), "rekkefly").unwrap();
        let endpoint: Value =
            serde_json::from_slice(&fs::read(dir.join("endpoint.json")).unwrap()).unwrap();
        let commands: Vec<&str> = endpoint["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        for expected in SUPPORTED_COMMANDS {
            assert!(commands.contains(expected), "missing {expected}");
        }
        let conflict = Mailbox::new(dir, OTHER_INSTANCE.into(), "rekkefly");
        assert!(conflict.is_err());
    }

    #[test]
    fn rejects_mismatched_instance_and_out_of_bounds_expiry() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("control");
        let mut mailbox = Mailbox::new(dir.clone(), INSTANCE.into(), "rekkefly").unwrap();
        let now = now_ms().unwrap();

        let mismatch_id = "00000000000000000000000000000001";
        write_request(
            &dir,
            mismatch_id,
            &json!({
                "id": mismatch_id,
                "instance": OTHER_INSTANCE,
                "command": "status",
                "args": {},
                "expiresUtcMilliseconds": now + 5_000
            }),
        );

        let expired_id = "00000000000000000000000000000002";
        write_request(
            &dir,
            expired_id,
            &json!({
                "id": expired_id,
                "instance": INSTANCE,
                "command": "status",
                "args": {},
                "expiresUtcMilliseconds": now.saturating_sub(1_000)
            }),
        );

        let too_far_id = "00000000000000000000000000000003";
        write_request(
            &dir,
            too_far_id,
            &json!({
                "id": too_far_id,
                "instance": INSTANCE,
                "command": "status",
                "args": {},
                "expiresUtcMilliseconds": now + 125_000
            }),
        );

        let mut executed = 0usize;
        mailbox
            .poll_now(|_, _| {
                executed += 1;
                Ok(json!({"ok": true}))
            })
            .unwrap();
        assert_eq!(executed, 0);

        for (id, needle) in [
            (mismatch_id, "endpoint instance"),
            (expired_id, "expired"),
            (too_far_id, "two minutes"),
        ] {
            let reply: Value =
                serde_json::from_slice(&fs::read(dir.join(format!("{id}.response.json"))).unwrap())
                    .unwrap();
            assert_eq!(reply["ok"], false);
            assert!(reply["error"].as_str().unwrap().contains(needle), "{reply}");
        }
    }

    #[test]
    fn idempotent_retry_delivers_cached_reply_without_reexecuting_on_write_failure() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("control");
        let mut mailbox = Mailbox::new(dir.clone(), INSTANCE.into(), "rekkefly").unwrap();
        let id = "0000000000000000000000000000000a";
        let req_path = write_request(
            &dir,
            id,
            &json!({
                "id": id,
                "instance": INSTANCE,
                "command": "step",
                "args": {},
                "expiresUtcMilliseconds": now_ms().unwrap() + 10_000
            }),
        );
        // Block atomic rename onto `<id>.response.json` by placing a directory there.
        let resp_path = dir.join(format!("{id}.response.json"));
        fs::create_dir(&resp_path).unwrap();

        let mut executions = 0usize;
        let first = mailbox.poll_now(|cmd, _| {
            assert_eq!(cmd, "step");
            executions += 1;
            Ok(json!({"stepped": executions}))
        });
        assert!(first.is_err());
        assert_eq!(executions, 1);
        assert!(req_path.is_file(), "request remains for retry");

        fs::remove_dir(&resp_path).unwrap();
        mailbox
            .poll_now(|_, _| {
                executions += 1;
                Ok(json!({"stepped": executions}))
            })
            .unwrap();
        assert_eq!(executions, 1, "must use cached reply without re-executing");
        assert!(!req_path.exists());
        let reply: Value = serde_json::from_slice(&fs::read(&resp_path).unwrap()).unwrap();
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["result"]["stepped"], 1);
    }

    #[test]
    fn throttled_poll_skips_directory_reads_within_40ms_window() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("control");
        let mut mailbox = Mailbox::new(dir.clone(), INSTANCE.into(), "rekkefly").unwrap();
        // First poll runs immediately and sets next_poll = now + 40 ms.
        mailbox.poll(|_, _| Ok(json!({}))).unwrap();

        let id = "0000000000000000000000000000000b";
        write_request(
            &dir,
            id,
            &json!({
                "id": id,
                "instance": INSTANCE,
                "command": "status",
                "args": {},
                "expiresUtcMilliseconds": now_ms().unwrap() + 10_000
            }),
        );
        let mut ran = false;
        mailbox
            .poll(|_, _| {
                ran = true;
                Ok(json!({}))
            })
            .unwrap();
        assert!(!ran, "immediate second poll must be throttled");

        mailbox
            .poll_now(|_, _| {
                ran = true;
                Ok(json!({}))
            })
            .unwrap();
        assert!(ran, "poll_now bypasses throttle");
    }
}
