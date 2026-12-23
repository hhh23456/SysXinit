//! Control channel between the running init and the user tools.
//!
//! A unix stream socket at `<run_dir>/control.sock` speaking a dead simple
//! line protocol so it can be driven from a shell with `socat`/`nc` when
//! debugging:
//!
//! ```text
//! client -> server:  status 00-udev\n
//! server -> client:  ● 00-udev is running (PID: 412)\nOK\n
//! ```
//!
//! The last line of a reply is always `OK` or `ERR <message>`.
//!
//! This replaces `initctl`'s `pgrep -f` guessing game with an authoritative
//! answer from the process that actually owns the services. When the daemon is
//! not running (or was built without the socket) the tools fall back to the
//! legacy `/proc` scan.

use std::io::{self, Read, Write};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;

use crate::util::{cstr, ensure_dir};

/// Commands understood by the daemon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    Ping,
    Version,
    Status(Option<String>),
    List,
    Start(String),
    Stop(String),
    Restart(String),
    Logs { service: String, lines: usize },
    PowerOff,
    Reboot,
    Halt,
    Reload,
}

impl Command {
    /// Parse one request line. `None` for an unknown command.
    pub fn parse(line: &str) -> Option<Command> {
        let mut parts = line.split_whitespace();
        let cmd = parts.next()?.to_ascii_lowercase();
        let arg = parts.next().map(|s| s.to_string());
        let arg2 = parts.next().map(|s| s.to_string());
        Some(match cmd.as_str() {
            "ping" => Command::Ping,
            "version" => Command::Version,
            "status" => Command::Status(arg),
            "list" => Command::List,
            "start" => Command::Start(arg?),
            "stop" => Command::Stop(arg?),
            "restart" => Command::Restart(arg?),
            "logs" | "log" => Command::Logs {
                service: arg?,
                lines: arg2.and_then(|s| s.parse().ok()).unwrap_or(50),
            },
            "poweroff" | "shutdown" => Command::PowerOff,
            "reboot" => Command::Reboot,
            "halt" => Command::Halt,
            "reload" => Command::Reload,
            _ => return None,
        })
    }

    pub fn name(&self) -> &'static str {
        match self {
            Command::Ping => "ping",
            Command::Version => "version",
            Command::Status(_) => "status",
            Command::List => "list",
            Command::Start(_) => "start",
            Command::Stop(_) => "stop",
            Command::Restart(_) => "restart",
            Command::Logs { .. } => "logs",
            Command::PowerOff => "poweroff",
            Command::Reboot => "reboot",
            Command::Halt => "halt",
            Command::Reload => "reload",
        }
    }
}

/// A reply: zero or more body lines plus a status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    pub ok: bool,
    pub body: Vec<String>,
}

impl Response {
    pub fn ok(body: Vec<String>) -> Self {
        Self { ok: true, body }
    }

    pub fn ok_line(line: impl Into<String>) -> Self {
        Self {
            ok: true,
            body: vec![line.into()],
        }
    }

    pub fn err(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            body: vec![message.into()],
        }
    }

    /// Wire format: body lines, then `OK` or `ERR`.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for line in &self.body {
            out.push_str(line);
            out.push('\n');
        }
        out.push_str(if self.ok { "OK\n" } else { "ERR\n" });
        out
    }

    /// Parse the wire format (tolerant of a truncated reply).
    pub fn parse(raw: &str) -> Response {
        let lines: Vec<&str> = raw.lines().collect();
        let mut body: Vec<String> = Vec::new();
        let mut ok = true;
        for (i, line) in lines.iter().enumerate() {
            let last = i + 1 == lines.len();
            if last {
                if *line == "OK" {
                    continue;
                }
                // `ERR message` is accepted too, for hand-written clients.
                if let Some(msg) = line.strip_prefix("ERR") {
                    ok = false;
                    let msg = msg.trim();
                    if !msg.is_empty() && body.is_empty() {
                        body.push(msg.to_string());
                    }
                    continue;
                }
            }
            body.push((*line).to_string());
        }
        Response { ok, body }
    }

    /// Body joined for printing.
    pub fn text(&self) -> String {
        self.body.join("\n")
    }
}

/// Bind the control socket (removing a stale one first).
pub fn bind_server(path: &Path) -> io::Result<UnixListener> {
    if let Some(parent) = path.parent() {
        ensure_dir(parent)?;
    }
    if path.exists() {
        // Only unlink sockets, never regular files.
        let meta = std::fs::symlink_metadata(path)?;
        if meta.file_type().is_socket() {
            std::fs::remove_file(path)?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists and is not a socket", path.display()),
            ));
        }
    }
    let listener = UnixListener::bind(path)?;
    // root:root, 0660 — initctl runs as root on a TuxLinux box.
    let c = cstr(path)?;
    unsafe {
        libc::chmod(c.as_ptr(), 0o660);
    }
    Ok(listener)
}

/// Read one request line from a client connection.
///
/// Reads until the newline (or EOF) rather than trusting a single `read()`:
/// a client may legally send the command and its terminator in separate
/// writes, and leaving a stray byte in the socket buffer turns the close into
/// an RST that the client sees as `ECONNRESET` instead of the reply.
pub fn read_request(stream: &mut UnixStream) -> io::Result<String> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 512];
    loop {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
        if raw.contains(&b'\n') || raw.len() > 4096 {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&raw).trim().to_string())
}

/// Send a reply and close.
pub fn write_response(stream: &mut UnixStream, response: &Response) -> io::Result<()> {
    stream.write_all(response.render().as_bytes())?;
    stream.flush()
}

/// Client side: send a command line and read the reply.
pub fn request(socket: &Path, command: &str) -> io::Result<Response> {
    let mut stream = UnixStream::connect(socket)?;
    // One write for the whole request: two writes can be split across reads.
    let payload = format!("{command}\n");
    stream.write_all(payload.as_bytes())?;
    stream.shutdown(std::net::Shutdown::Write)?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw)?;
    Ok(Response::parse(&raw))
}

/// Is a control socket present and answering?
pub fn daemon_reachable(socket: &Path) -> bool {
    matches!(request(socket, "ping"), Ok(r) if r.ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn parses_commands() {
        assert_eq!(Command::parse("ping"), Some(Command::Ping));
        assert_eq!(
            Command::parse("STATUS 00-udev"),
            Some(Command::Status(Some("00-udev".into())))
        );
        assert_eq!(Command::parse("status"), Some(Command::Status(None)));
        assert_eq!(
            Command::parse("start dbus"),
            Some(Command::Start("dbus".into()))
        );
        assert_eq!(
            Command::parse("logs dbus 120"),
            Some(Command::Logs {
                service: "dbus".into(),
                lines: 120
            })
        );
        assert_eq!(Command::parse("reboot"), Some(Command::Reboot));
        assert_eq!(Command::parse("nonsense"), None);
        assert_eq!(Command::parse("start"), None);
    }

    #[test]
    fn response_round_trip() {
        let ok = Response::ok(vec!["one".into(), "two".into()]);
        assert_eq!(ok.render(), "one\ntwo\nOK\n");
        let parsed = Response::parse(&ok.render());
        assert!(parsed.ok);
        assert_eq!(parsed.body, vec!["one", "two"]);

        let err = Response::err("no such service");
        assert_eq!(err.render(), "no such service\nERR\n");
        let parsed = Response::parse(&err.render());
        assert!(!parsed.ok);
        assert_eq!(parsed.text(), "no such service");

        // `ERR message` from a hand-written client still parses.
        let parsed = Response::parse("ERR boom\n");
        assert!(!parsed.ok);
        assert_eq!(parsed.text(), "boom");

        // Tolerate a truncated reply (daemon died mid-write).
        let parsed = Response::parse("partial line");
        assert!(parsed.ok);
        assert_eq!(parsed.text(), "partial line");
    }

    #[test]
    fn read_request_survives_a_split_write() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        a.write_all(b"sta").unwrap();
        a.flush().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        a.write_all(b"tus now\n").unwrap();
        assert_eq!(read_request(&mut b).unwrap(), "status now");
    }

    #[test]
    fn server_client_round_trip() {
        let dir = std::env::temp_dir().join(format!("tux-ctl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("control.sock");
        let _ = std::fs::remove_file(&sock);
        let listener = bind_server(&sock).unwrap();

        let handle = thread::spawn(move || {
            // Two connections: the explicit request, then the reachability probe.
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let req = read_request(&mut stream).unwrap();
                assert_eq!(req, "ping");
                write_response(&mut stream, &Response::ok_line("pong")).unwrap();
            }
        });

        let reply = request(&sock, "ping").unwrap();
        assert!(reply.ok);
        assert_eq!(reply.text(), "pong");
        assert!(daemon_reachable(&sock));
        handle.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn bind_refuses_to_clobber_a_regular_file() {
        let dir = std::env::temp_dir().join(format!("tux-ctl-clobber-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("control.sock");
        std::fs::write(&path, b"not a socket").unwrap();
        let err = bind_server(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        std::fs::remove_dir_all(&dir).ok();
    }
}
