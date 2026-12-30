//! Single instance: a second `markdone` launch hands its files to the running instance
//! (which opens them as tabs and raises its window) and exits.
//!
//! The running instance listens on a local socket: a socket file in the user's
//! runtime directory (`$XDG_RUNTIME_DIR/markdone.sock`, private to the user) on Unix, a
//! per-user named pipe on Windows. A launch first tries to connect: if an instance
//! answers, the files are sent and the launch exits; otherwise it becomes the listener
//! (replacing a socket file left behind by a crash).
//!
//! Protocol: the client sends each path followed by a NUL byte, then an empty record (a
//! lone NUL) as the end, then the activation token its launcher gave it (NUL-terminated,
//! empty if none), with which the instance may raise its window on Wayland. The token
//! comes after the end so that an older instance, still running after an update, just
//! ignores it. The server answers `ok\n` once it has queued the files. No files means
//! "just bring the window up". An instance restarting after an update
//! answers `retiring\n` instead: the launch then waits for it to exit and takes over.

use std::io::{self, BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use interprocess::local_socket::prelude::*;
use interprocess::local_socket::{ListenerOptions, Name, Stream};

/// How long a launch waits for the running instance to acknowledge its files.
const ACK_TIMEOUT: Duration = Duration::from_secs(3);

/// The answer of an instance about to exit (it restarts after an update): the launch
/// waits for it to be gone, then becomes the instance.
const RETIRING: &str = "retiring";

/// How long a launch waits for a retiring instance to exit.
const RETIRE_WAIT: Duration = Duration::from_secs(15);

/// Set by [`retire`].
static RETIRED: AtomicBool = AtomicBool::new(false);

/// Stop serving other launches: from now on they wait for this process to exit and take
/// over (used before starting the updated program).
pub fn retire() {
    RETIRED.store(true, Ordering::SeqCst);
}

/// Outcome of [`claim`].
pub enum Instance {
    /// No other instance: this process serves future launches.
    Primary(LocalSocketListener),
    /// The files were handed to the running instance: this process should exit.
    Forwarded,
    /// Neither (no socket support, or the other instance did not answer): run as an
    /// independent instance.
    Standalone,
}

#[cfg(unix)]
fn socket_name() -> io::Result<Name<'static>> {
    use interprocess::local_socket::GenericFilePath;
    let dir = dirs::runtime_dir().unwrap_or_else(|| {
        // No XDG runtime dir: a per-user name in the temporary directory.
        let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
        std::env::temp_dir().join(format!("markdone-{user}"))
    });
    std::fs::create_dir_all(&dir)?;
    dir.join("markdone.sock")
        .to_fs_name::<GenericFilePath>()
        .map(|n| n.into_owned())
}

#[cfg(windows)]
fn socket_name() -> io::Result<Name<'static>> {
    use interprocess::local_socket::GenericNamespaced;
    let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
    format!("markdone-{user}.sock")
        .to_ns_name::<GenericNamespaced>()
        .map(|n| n.into_owned())
}

/// The activation token this launch got from the file manager or launcher, if any.
fn activation_token() -> Option<String> {
    std::env::var("XDG_ACTIVATION_TOKEN")
        .ok()
        .filter(|t| !t.is_empty())
}

/// Hand `paths` (absolute) to a running instance, or become the instance.
pub fn claim(paths: &[PathBuf]) -> Instance {
    let name = match socket_name() {
        Ok(name) => name,
        Err(e) => {
            eprintln!("[markdone] single instance unavailable: {e}");
            return Instance::Standalone;
        }
    };
    let token = activation_token();
    let start = Instant::now();
    while let Ok(stream) = Stream::connect(name.clone()) {
        match forward(stream, paths, token.as_deref()) {
            Ok(Answer::Taken) => return Instance::Forwarded,
            Ok(Answer::Retiring) if start.elapsed() < RETIRE_WAIT => {
                std::thread::sleep(Duration::from_millis(200));
            }
            Ok(Answer::Retiring) => {
                eprintln!("[markdone] the running instance does not exit; starting a new one");
                return Instance::Standalone;
            }
            Err(e) => {
                eprintln!(
                    "[markdone] the running instance did not answer ({e}); starting a new one"
                );
                return Instance::Standalone;
            }
        }
    }
    // Nobody listening: take the name over (a stale socket file is replaced).
    match ListenerOptions::new()
        .name(name)
        .try_overwrite(true)
        .create_sync()
    {
        Ok(listener) => Instance::Primary(listener),
        Err(e) => {
            eprintln!("[markdone] cannot listen for other launches: {e}");
            Instance::Standalone
        }
    }
}

/// How the running instance answered a launch.
enum Answer {
    /// It opens the files.
    Taken,
    /// It is exiting: try again.
    Retiring,
}

/// Let the running instance come to the foreground. Windows grants that to the program the
/// user just launched (this one), which may pass it on to one other process; without it
/// the instance could only flash its taskbar button. Best effort: the files are handed
/// over anyway.
#[cfg(windows)]
fn yield_foreground(stream: &Stream) {
    use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
    let pid = match stream.peer_creds() {
        Ok(creds) => creds.pid(),
        Err(e) => {
            eprintln!("[markdone] unknown process id of the running instance: {e}");
            return;
        }
    };
    if let Some(pid) = pid {
        // SAFETY: a plain call taking a process id. It fails when this process may not
        // take the foreground itself (e.g. launched in the background).
        unsafe { AllowSetForegroundWindow(pid) };
    }
}

fn forward(mut stream: Stream, paths: &[PathBuf], token: Option<&str>) -> io::Result<Answer> {
    // Before the request: the instance may raise its window as soon as it reads it.
    #[cfg(windows)]
    yield_foreground(&stream);
    stream.write_all(&encode(paths, token))?;
    stream.flush()?;
    // Wait for the acknowledgement on a helper thread (sync streams have no timeout).
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut answer = String::new();
        let result = BufReader::new(stream)
            .read_line(&mut answer)
            .map(|_| answer);
        let _ = tx.send(result);
    });
    match rx.recv_timeout(ACK_TIMEOUT) {
        Ok(Ok(answer)) if answer.trim_end() == "ok" => Ok(Answer::Taken),
        Ok(Ok(answer)) if answer.trim_end() == RETIRING => Ok(Answer::Retiring),
        Ok(Ok(answer)) => Err(io::Error::other(format!("unexpected answer {answer:?}"))),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "no answer")),
    }
}

/// Serve launches forever on a background thread: each connection's files go to
/// `on_open` (an empty list = raise the window), with the launch's activation token.
pub fn serve(
    listener: LocalSocketListener,
    on_open: impl Fn(Vec<PathBuf>, Option<String>) + Send + 'static,
) {
    std::thread::Builder::new()
        .name("markdone-instance".into())
        .spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { continue };
                let mut reader = BufReader::new(conn);
                match read_request(&mut reader) {
                    Ok(_) if RETIRED.load(Ordering::SeqCst) => {
                        let _ = reader
                            .get_mut()
                            .write_all(format!("{RETIRING}\n").as_bytes());
                    }
                    Ok((paths, token)) => {
                        on_open(paths, token);
                        let _ = reader.get_mut().write_all(b"ok\n");
                    }
                    Err(e) => eprintln!("[markdone] bad request from another launch: {e}"),
                }
            }
        })
        .expect("spawn the instance listener");
}

fn encode(paths: &[PathBuf], token: Option<&str>) -> Vec<u8> {
    let mut out = Vec::new();
    for path in paths {
        out.extend_from_slice(path_bytes(path).as_ref());
        out.push(0);
    }
    out.push(0); // end of the paths
    out.extend_from_slice(token.unwrap_or_default().as_bytes());
    out.push(0);
    out
}

/// Read one NUL-terminated record.
fn read_record(reader: &mut impl BufRead) -> io::Result<Vec<u8>> {
    let mut record = Vec::new();
    reader.read_until(0, &mut record)?;
    if record.pop() != Some(0) {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated request",
        ));
    }
    Ok(record)
}

/// Read a launch's request: its paths and its activation token.
fn read_request(reader: &mut impl BufRead) -> io::Result<(Vec<PathBuf>, Option<String>)> {
    let paths = read_paths(reader)?;
    let token = String::from_utf8(read_record(reader)?).ok();
    Ok((paths, token.filter(|t| !t.is_empty())))
}

/// Read NUL-terminated paths up to the empty end record.
fn read_paths(reader: &mut impl BufRead) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    loop {
        let record = read_record(reader)?;
        if record.is_empty() {
            return Ok(paths);
        }
        paths.push(path_from_bytes(record));
        if paths.len() > 10_000 {
            return Err(io::Error::other("too many paths"));
        }
    }
}

#[cfg(unix)]
fn path_bytes(path: &std::path::Path) -> std::borrow::Cow<'_, [u8]> {
    use std::os::unix::ffi::OsStrExt;
    std::borrow::Cow::Borrowed(path.as_os_str().as_bytes())
}

#[cfg(unix)]
fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    PathBuf::from(std::ffi::OsString::from_vec(bytes))
}

#[cfg(not(unix))]
fn path_bytes(path: &std::path::Path) -> std::borrow::Cow<'_, [u8]> {
    std::borrow::Cow::Owned(path.to_string_lossy().into_owned().into_bytes())
}

#[cfg(not(unix))]
fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_round_trip_including_spaces_and_newlines() {
        let paths = vec![
            PathBuf::from("/a/b c.md"),
            PathBuf::from("/x/strano\nnome.md"),
            PathBuf::from("/è/ü.md"),
        ];
        let bytes = encode(&paths, Some("token-1"));
        assert_eq!(
            read_request(&mut &bytes[..]).unwrap(),
            (paths.clone(), Some("token-1".into()))
        );
        // An older instance reads just the paths.
        assert_eq!(read_paths(&mut &bytes[..]).unwrap(), paths);
        // No files, no token.
        assert_eq!(
            read_request(&mut &encode(&[], None)[..]).unwrap(),
            (Vec::new(), None)
        );
        // A truncated request is an error, not a partial open.
        assert!(read_request(&mut &bytes[..bytes.len() - 1]).is_err());
    }

    /// A real socket: a second launch's files reach the first instance, in order.
    #[cfg(unix)]
    #[test]
    fn a_second_launch_forwards_its_files() {
        use interprocess::local_socket::GenericFilePath;
        let path = std::env::temp_dir().join(format!("markdone-test-{}.sock", std::process::id()));
        let name = path
            .clone()
            .to_fs_name::<GenericFilePath>()
            .unwrap()
            .into_owned();
        let listener = ListenerOptions::new()
            .name(name.clone())
            .try_overwrite(true)
            .create_sync()
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        serve(listener, move |paths, token| {
            let _ = tx.send((paths, token));
        });
        let sent = vec![PathBuf::from("/tmp/one.md"), PathBuf::from("/tmp/two.md")];
        forward(Stream::connect(name).unwrap(), &sent, Some("tok")).unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (sent, Some("tok".into()))
        );
        let _ = std::fs::remove_file(path);
    }
}
