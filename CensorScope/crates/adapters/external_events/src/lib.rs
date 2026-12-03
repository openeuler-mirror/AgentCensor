//! Unix-socket ingress for versioned AgentCensor external events.

use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use agentcensor_events::{
    AckFrame, EventFrame, ExternalEvent, PROTOCOL_VERSION, read_frame, validate_event, write_frame,
};

pub type EventHandler = dyn Fn(ExternalEvent) -> Result<(), String> + Send + Sync + 'static;

const MAX_CONNECTIONS: usize = 64;

pub struct ExternalEventServer {
    stop: Arc<AtomicBool>,
    socket_path: PathBuf,
    join: Option<JoinHandle<()>>,
}

impl ExternalEventServer {
    pub fn start(
        socket_path: &Path,
        socket_mode: u32,
        handler: Arc<EventHandler>,
    ) -> io::Result<Self> {
        prepare_socket(socket_path)?;
        let listener = UnixListener::bind(socket_path)?;
        listener.set_nonblocking(true)?;
        fs::set_permissions(socket_path, fs::Permissions::from_mode(socket_mode))?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let path = socket_path.to_path_buf();
        let join = thread::Builder::new()
            .name("censorscope-external-events".to_string())
            .spawn(move || run(listener, thread_stop, handler))?;
        Ok(Self {
            stop,
            socket_path: path,
            join: Some(join),
        })
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}

impl Drop for ExternalEventServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run(listener: UnixListener, stop: Arc<AtomicBool>, handler: Arc<EventHandler>) {
    let mut connections: Vec<JoinHandle<()>> = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        let mut index = 0;
        while index < connections.len() {
            if connections[index].is_finished() {
                let _ = connections.swap_remove(index).join();
            } else {
                index += 1;
            }
        }
        // Bound worker threads and frame buffers; leave excess connections in
        // the listener backlog until an existing connection finishes.
        if connections.len() >= MAX_CONNECTIONS {
            thread::sleep(Duration::from_millis(25));
            continue;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let connection_stop = Arc::clone(&stop);
                let connection_handler = Arc::clone(&handler);
                match thread::Builder::new()
                    .name("censorscope-event-client".to_string())
                    .spawn(move || {
                        if let Err(error) =
                            handle_connection(stream, &connection_stop, &connection_handler)
                            && !connection_stop.load(Ordering::Relaxed)
                        {
                            tracing::warn!(error = %error, "external event connection failed");
                        }
                    }) {
                    Ok(connection) => connections.push(connection),
                    Err(error) => {
                        tracing::warn!(error = %error, "external event worker could not start");
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(error) => {
                tracing::warn!(error = %error, "external event accept failed");
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
    for connection in connections {
        let _ = connection.join();
    }
}

struct ConnectionReader<'a> {
    stream: &'a mut UnixStream,
    stop: &'a AtomicBool,
}

impl Read for ConnectionReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        // Timeouts only poll for shutdown. Retry inside Read so read_frame
        // retains its partially read header/payload rather than starting a
        // new frame at the next byte. This also applies to the initial Hello.
        while !self.stop.load(Ordering::Relaxed) {
            match self.stream.read(buffer) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) => {}
                result => return result,
            }
        }
        Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "server stopping",
        ))
    }
}

fn handle_connection(
    mut stream: UnixStream,
    stop: &AtomicBool,
    handler: &Arc<EventHandler>,
) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_millis(250)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let Some(EventFrame::Hello(hello)) = read_frame(ConnectionReader {
        stream: &mut stream,
        stop,
    })
    .map_err(io::Error::other)?
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "external event connection requires hello",
        ));
    };
    if hello.protocol_version != PROTOCOL_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported external event protocol",
        ));
    }
    while !stop.load(Ordering::Relaxed) {
        let frame = match read_frame(ConnectionReader {
            stream: &mut stream,
            stop,
        }) {
            Ok(Some(frame)) => frame,
            Ok(None) => return Ok(()),
            Err(error) => return Err(io::Error::other(error)),
        };
        let events = match frame {
            EventFrame::Event(event) => vec![event],
            EventFrame::Batch(events) => events,
            _ => continue,
        };
        for event in events {
            validate_event(&event).map_err(io::Error::other)?;
            let ack = AckFrame {
                source_instance_id: event.source_instance_id.clone(),
                source_sequence: event.source_sequence,
            };
            handler(event).map_err(io::Error::other)?;
            write_frame(&mut stream, &EventFrame::Ack(ack)).map_err(io::Error::other)?;
        }
    }
    Ok(())
}

fn prepare_socket(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if path.exists() {
        if UnixStream::connect(path).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("external event socket {} is active", path.display()),
            ));
        }
        fs::remove_file(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::net::Shutdown;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    use agentcensor_events::{
        CorrelationContext, EventSource, EventSubject, EventTarget, HelloFrame, SCHEMA_VERSION,
        SecurityCategory, SecurityDecision, SecurityEvent,
    };

    use super::*;

    #[test]
    fn acknowledges_an_event_after_the_handler_accepts_it() {
        let temporary = tempfile::tempdir().expect("tempdir");
        let socket = temporary.path().join("events.sock");
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        let mut server = ExternalEventServer::start(
            &socket,
            0o600,
            Arc::new(move |_| {
                counter.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }),
        )
        .expect("start server");
        let mut stream = UnixStream::connect(&socket).expect("connect");
        write_frame(
            &mut stream,
            &EventFrame::Hello(HelloFrame {
                protocol_version: PROTOCOL_VERSION,
                producer: "test".into(),
                instance_id: "producer".into(),
            }),
        )
        .expect("hello");
        write_frame(&mut stream, &EventFrame::Event(event())).expect("event");
        assert_eq!(
            read_frame(&mut stream).expect("ack"),
            Some(EventFrame::Ack(AckFrame {
                source_instance_id: "guard-boot".into(),
                source_sequence: 7,
            }))
        );
        assert_eq!(accepted.load(Ordering::Relaxed), 1);
        drop(stream);
        server.stop();
    }

    fn test_server() -> (tempfile::TempDir, ExternalEventServer, Arc<AtomicUsize>) {
        let temporary = tempfile::tempdir().expect("tempdir");
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        let server = ExternalEventServer::start(
            &temporary.path().join("events.sock"),
            0o600,
            Arc::new(move |_| {
                counter.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }),
        )
        .expect("start server");
        (temporary, server, accepted)
    }

    fn hello() -> EventFrame {
        EventFrame::Hello(HelloFrame {
            protocol_version: PROTOCOL_VERSION,
            producer: "test".into(),
            instance_id: "producer".into(),
        })
    }

    fn connect(socket: &Path) -> UnixStream {
        let stream = UnixStream::connect(socket).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("read timeout");
        stream
    }

    fn send_event_and_check_ack(stream: &mut UnixStream, sequence: u64) {
        let mut next = event();
        next.source_sequence = sequence;
        write_frame(&mut *stream, &EventFrame::Event(next)).expect("event");
        check_ack(stream, sequence);
    }

    fn check_ack(stream: &mut UnixStream, sequence: u64) {
        assert_eq!(
            read_frame(stream).expect("ack"),
            Some(EventFrame::Ack(AckFrame {
                source_instance_id: "guard-boot".into(),
                source_sequence: sequence,
            }))
        );
    }

    fn check_closed(stream: &mut UnixStream) {
        let result = stream.read(&mut [0]);
        assert!(
            matches!(&result, Ok(0))
                || matches!(&result, Err(error) if matches!(
                    error.kind(),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                )),
            "expected closed connection, got {result:?}"
        );
    }

    #[test]
    fn persistent_producer_does_not_block_other_connections() {
        let (temporary, mut server, accepted) = test_server();
        let socket = temporary.path().join("events.sock");
        let mut first = connect(&socket);
        write_frame(&mut first, &hello()).expect("hello");
        send_event_and_check_ack(&mut first, 1);

        // Even a connection which has not sent Hello must not block others.
        let _idle = connect(&socket);
        let mut second = connect(&socket);
        write_frame(&mut second, &hello()).expect("hello");
        send_event_and_check_ack(&mut second, 2);
        send_event_and_check_ack(&mut first, 3);
        assert_eq!(accepted.load(Ordering::Relaxed), 3);
        server.stop();
    }

    #[test]
    fn fragmented_frames_survive_read_timeouts() {
        for (is_hello, split) in [(true, 2), (true, 20), (false, 2), (false, 20)] {
            let (temporary, mut server, accepted) = test_server();
            let mut stream = connect(&temporary.path().join("events.sock"));
            let frame = if is_hello {
                hello()
            } else {
                write_frame(&mut stream, &hello()).expect("hello");
                EventFrame::Event(event())
            };
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &frame).expect("encode frame");
            stream.write_all(&bytes[..split]).expect("frame prefix");
            // Exceed the server's 250ms read timeout inside the header or body.
            thread::sleep(Duration::from_millis(400));
            stream.write_all(&bytes[split..]).expect("frame suffix");
            if is_hello {
                send_event_and_check_ack(&mut stream, 7);
            } else {
                check_ack(&mut stream, 7);
            }
            // A second frame checks that framing stays aligned after resuming.
            send_event_and_check_ack(&mut stream, 8);
            assert_eq!(accepted.load(Ordering::Relaxed), 2);
            server.stop();
        }
    }

    #[test]
    fn stop_joins_connections_waiting_for_hello_header_or_payload() {
        let (temporary, mut server, _) = test_server();
        let socket = temporary.path().join("events.sock");
        let mut clients = Vec::new();
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &hello()).expect("encode hello");
        for prefix in [0, 2, 20, bytes.len()] {
            let mut stream = connect(&socket);
            stream.write_all(&bytes[..prefix]).expect("partial hello");
            clients.push(stream);
        }
        let mut active = connect(&socket);
        write_frame(&mut active, &hello()).expect("hello");
        send_event_and_check_ack(&mut active, 1);
        clients.push(active);

        let started = Instant::now();
        server.stop();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!socket.exists());
        for mut stream in clients {
            check_closed(&mut stream);
        }
        server.stop();
    }

    #[test]
    fn malformed_or_truncated_frames_only_close_their_connection() {
        let (temporary, mut server, accepted) = test_server();
        let socket = temporary.path().join("events.sock");
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &hello()).expect("encode hello");
        let oversized = (agentcensor_events::contract::MAX_FRAME_BYTES as u32 + 1).to_le_bytes();
        for invalid in [&[0; 4][..], &oversized, &bytes[..2], &bytes[..20]] {
            let mut stream = connect(&socket);
            stream.write_all(invalid).expect("invalid frame");
            stream.shutdown(Shutdown::Write).expect("shutdown write");
            check_closed(&mut stream);
        }
        let mut stream = connect(&socket);
        write_frame(&mut stream, &hello()).expect("hello");
        send_event_and_check_ack(&mut stream, 1);
        assert_eq!(accepted.load(Ordering::Relaxed), 1);
        server.stop();
    }

    #[test]
    fn connection_limit_releases_capacity_after_a_producer_disconnects() {
        let (temporary, mut server, accepted) = test_server();
        let socket = temporary.path().join("events.sock");
        let mut clients = Vec::new();
        for sequence in 1..=MAX_CONNECTIONS {
            let mut stream = connect(&socket);
            write_frame(&mut stream, &hello()).expect("hello");
            send_event_and_check_ack(&mut stream, sequence as u64);
            clients.push(stream);
        }
        let mut waiting = connect(&socket);
        write_frame(&mut waiting, &hello()).expect("hello");
        write_frame(&mut waiting, &EventFrame::Event(event())).expect("event");
        waiting
            .set_read_timeout(Some(Duration::from_millis(150)))
            .expect("timeout");
        assert!(matches!(
            waiting.read(&mut [0]),
            Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
        ));
        assert_eq!(accepted.load(Ordering::Relaxed), MAX_CONNECTIONS);

        drop(clients.pop());
        waiting
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        check_ack(&mut waiting, 7);
        assert_eq!(accepted.load(Ordering::Relaxed), MAX_CONNECTIONS + 1);
        server.stop();
    }

    fn event() -> ExternalEvent {
        ExternalEvent {
            schema_version: SCHEMA_VERSION,
            source: EventSource::CensorGuard,
            source_instance_id: "guard-boot".into(),
            source_sequence: 7,
            occurred_at_ns: 10,
            subject: EventSubject {
                pid: 5,
                tgid: 5,
                comm: Some("test".into()),
                domain_id: Some(3),
                domain: Some("pivot-test".into()),
            },
            event: SecurityEvent {
                category: SecurityCategory::File,
                operation: "file.open_read".into(),
                decision: SecurityDecision::Deny,
                target: EventTarget {
                    path: Some("/etc/shadow".into()),
                    ..EventTarget::default()
                },
                policy: None,
            },
            correlation: Some(CorrelationContext {
                trace_id: Some(1),
                ..CorrelationContext::default()
            }),
            attributes: BTreeMap::new(),
        }
    }
}
