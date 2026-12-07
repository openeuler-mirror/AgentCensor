use crate::event::EventHub;
use crate::runtime::{Runtime, RuntimeError};
use censorguard_common::protocol::{
    Operation, Request, Response, RpcError, RpcErrorCode, RpcMethod, RpcRequest, RpcResponse,
    RpcResult, VERSION, read_json_line, validate_version, write_json_line,
};
use nix::fcntl::{AT_FDCWD, RenameFlags, renameat2};
use nix::sys::socket::{MsgFlags, getsockopt, recv, sockopt::PeerCredentials};
use nix::unistd::{Gid, chown, geteuid};
use std::fs;
use std::io::{self, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::thread;
use std::time::Duration;

/// Per-socket role: the socket a client connected on bounds which ops it may call,
/// ahead of any uid-based privilege check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SocketRole {
    /// ctl.sock: full op set (root/gateway uid still required for write ops).
    Admin,
    /// dsh.sock: self-serve attach/heartbeat/tree only; the peer can only act on itself.
    Dsh,
    /// ui.sock: delegated control plane for the gRPC adapter; read + whitelisted group writes.
    Ui,
}

fn role_allows(role: SocketRole, method: &RpcMethod) -> bool {
    match role {
        SocketRole::Admin => !matches!(
            method,
            RpcMethod::AttachSelf
                | RpcMethod::StatusSelf
                | RpcMethod::TreeSelf
                | RpcMethod::RegisterSelf
        ),
        SocketRole::Dsh => matches!(
            method,
            RpcMethod::AttachSelf | RpcMethod::StatusSelf | RpcMethod::TreeSelf
        ),
        SocketRole::Ui => matches!(
            method,
            RpcMethod::Health
                | RpcMethod::GetCapabilities
                | RpcMethod::GetMetrics
                | RpcMethod::ListScopes
                | RpcMethod::ListTrees
                | RpcMethod::GetPolicy
                | RpcMethod::ValidatePolicy
                | RpcMethod::ApplyPolicy
                | RpcMethod::SetSwitches
        ),
    }
}

pub fn start_control(
    path: &Path,
    socket_group: Option<Gid>,
    runtime: Arc<Runtime>,
    hub: Arc<EventHub>,
    gateway_uid: Option<u32>,
) -> Result<thread::JoinHandle<()>, io::Error> {
    // ctl.sock is root-only by default (0600); an explicit socket group widens it to 0660.
    let mode = if socket_group.is_some() { 0o660 } else { 0o600 };
    let listener = listen(path, socket_group, mode)?;
    thread::Builder::new()
        .name("censorguard-control".into())
        .spawn(move || {
            for connection in listener.incoming() {
                match connection {
                    Ok(stream) => {
                        let runtime = Arc::clone(&runtime);
                        let hub = Arc::clone(&hub);
                        let _ = thread::Builder::new()
                            .name("censorguard-control-client".into())
                            .spawn(move || {
                                handle_control(
                                    stream,
                                    &runtime,
                                    &hub,
                                    gateway_uid,
                                    SocketRole::Admin,
                                );
                            });
                    }
                    Err(error) => eprintln!("control accept failed: {error}"),
                }
            }
        })
}

pub fn start_dsh(
    path: &Path,
    runtime: Arc<Runtime>,
    hub: Arc<EventHub>,
) -> Result<thread::JoinHandle<()>, io::Error> {
    // 0666: any local user may attach *itself*; SO_PEERCRED makes the pid unforgeable
    // and the role ACL restricts this socket to the self-serve ops.
    let listener = listen(path, None, 0o666)?;
    thread::Builder::new()
        .name("censorguard-dsh".into())
        .spawn(move || {
            for connection in listener.incoming() {
                match connection {
                    Ok(stream) => {
                        let runtime = Arc::clone(&runtime);
                        let hub = Arc::clone(&hub);
                        let _ = thread::Builder::new()
                            .name("censorguard-dsh-client".into())
                            .spawn(move || {
                                handle_control(stream, &runtime, &hub, None, SocketRole::Dsh);
                            });
                    }
                    Err(error) => eprintln!("dsh accept failed: {error}"),
                }
            }
        })
}

pub fn start_ui(
    path: &Path,
    runtime: Arc<Runtime>,
    hub: Arc<EventHub>,
) -> Result<thread::JoinHandle<()>, io::Error> {
    // 0666: the gRPC adapter runs unprivileged; the role ACL limits this socket to
    // reads plus whitelisted DSH group writes. Production may tighten via group.
    let listener = listen(path, None, 0o666)?;
    thread::Builder::new()
        .name("censorguard-ui".into())
        .spawn(move || {
            for connection in listener.incoming() {
                match connection {
                    Ok(stream) => {
                        let runtime = Arc::clone(&runtime);
                        let hub = Arc::clone(&hub);
                        let _ = thread::Builder::new()
                            .name("censorguard-ui-client".into())
                            .spawn(move || {
                                handle_control(stream, &runtime, &hub, None, SocketRole::Ui);
                            });
                    }
                    Err(error) => eprintln!("ui accept failed: {error}"),
                }
            }
        })
}

pub fn start_events(
    path: &Path,
    socket_group: Option<Gid>,
    hub: Arc<EventHub>,
) -> Result<thread::JoinHandle<()>, io::Error> {
    // 0666 read-only event stream; subscribers only ever receive data.
    let mode = if socket_group.is_some() { 0o660 } else { 0o666 };
    let listener = listen(path, socket_group, mode)?;
    thread::Builder::new()
        .name("censorguard-events".into())
        .spawn(move || {
            for connection in listener.incoming() {
                match connection {
                    Ok(stream) => {
                        let receiver = hub.subscribe();
                        let _ = thread::Builder::new()
                            .name("censorguard-event-client".into())
                            .spawn(move || {
                                let mut stream = stream;
                                if stream
                                    .set_write_timeout(Some(Duration::from_secs(2)))
                                    .is_err()
                                {
                                    return;
                                }
                                // Serialize in memory: serde otherwise writes each JSON token
                                // to the socket separately and stalls burst consumers.
                                let mut frame = Vec::new();
                                loop {
                                    // Detect idle disconnects without waiting for the next audit event.
                                    match recv(
                                        stream.as_raw_fd(),
                                        &mut [0u8; 1],
                                        MsgFlags::MSG_PEEK | MsgFlags::MSG_DONTWAIT,
                                    ) {
                                        Err(nix::errno::Errno::EAGAIN) => {}
                                        Err(nix::errno::Errno::EINTR) => continue,
                                        _ => return, // EOF, error, or input on this receive-only socket
                                    }
                                    match receiver.recv_timeout(Duration::from_millis(100)) {
                                        Ok(event) => {
                                            frame.clear();
                                            // Drain only already queued events; cap each write
                                            // at 64 frames without delaying an isolated event.
                                            for event in std::iter::once(event)
                                                .chain(receiver.try_iter().take(63))
                                            {
                                                if write_json_line(&mut frame, &event).is_err() {
                                                    return;
                                                }
                                            }
                                            if stream.write_all(&frame).is_err() {
                                                return;
                                            }
                                        }
                                        Err(RecvTimeoutError::Timeout) => {}
                                        Err(RecvTimeoutError::Disconnected) => return,
                                    }
                                }
                            });
                    }
                    Err(error) => eprintln!("events accept failed: {error}"),
                }
            }
        })
}

pub fn start_launch(
    path: &Path,
    socket_group: Option<Gid>,
    runtime: Arc<Runtime>,
) -> Result<thread::JoinHandle<()>, io::Error> {
    let listener = listen(path, socket_group, 0o660)?;
    thread::Builder::new()
        .name("censorguard-launch".into())
        .spawn(move || {
            for connection in listener.incoming() {
                match connection {
                    Ok(stream) => {
                        let runtime = Arc::clone(&runtime);
                        let _ = thread::Builder::new()
                            .name("censorguard-launch-client".into())
                            .spawn(move || handle_launch(stream, &runtime));
                    }
                    Err(error) => eprintln!("launch accept failed: {error}"),
                }
            }
        })
}

fn handle_control(
    mut stream: UnixStream,
    runtime: &Runtime,
    hub: &EventHub,
    gateway_uid: Option<u32>,
    role: SocketRole,
) {
    let timeout = Some(Duration::from_secs(30));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);
    let value = match read_json_line::<serde_json::Value>(&mut BufReader::new(&stream)) {
        Ok(value) => value,
        Err(error) => {
            let _ = write_json_line(&mut stream, &failure(format!("invalid request: {error}")));
            return;
        }
    };
    let credentials = match getsockopt(&stream, PeerCredentials) {
        Ok(credentials) => credentials,
        Err(error) => {
            let _ = write_json_line(
                &mut stream,
                &failure(format!("cannot read peer credentials: {error}")),
            );
            return;
        }
    };
    let peer_uid = credentials.uid();
    let peer_pid = u32::try_from(credentials.pid()).ok();
    if value.get("method").is_some() {
        let request_id = value
            .get("request_id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let response = match serde_json::from_value::<RpcRequest>(value) {
            Ok(request) => {
                dispatch_rpc(runtime, hub, request, peer_uid, peer_pid, gateway_uid, role)
            }
            Err(error) => rpc_failure(
                request_id,
                RpcErrorCode::InvalidRequest,
                format!("invalid v2 request: {error}"),
                None,
            ),
        };
        let _ = write_json_line(&mut stream, &response);
    } else if role == SocketRole::Admin {
        let response = match serde_json::from_value::<Request>(value) {
            Ok(request) => {
                if let Err(error) = validate_version(request.version) {
                    failure(error.to_string())
                } else {
                    dispatch(runtime, hub, request, peer_uid, gateway_uid)
                }
            }
            Err(error) => failure(format!("invalid legacy request: {error}")),
        };
        let _ = write_json_line(&mut stream, &response);
    } else {
        let _ = write_json_line(
            &mut stream,
            &failure("legacy v1 protocol is only accepted on the control socket"),
        );
    }
}

fn handle_launch(mut stream: UnixStream, runtime: &Runtime) {
    let timeout = Some(Duration::from_secs(10));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);
    let request = match read_json_line::<RpcRequest>(&mut BufReader::new(&stream)) {
        Ok(request) => request,
        Err(error) => {
            let response = rpc_failure(
                String::new(),
                RpcErrorCode::InvalidRequest,
                format!("invalid launcher request: {error}"),
                None,
            );
            let _ = write_json_line(&mut stream, &response);
            return;
        }
    };
    let credentials = match getsockopt(&stream, PeerCredentials) {
        Ok(credentials) => credentials,
        Err(error) => {
            let response = rpc_failure(
                request.request_id,
                RpcErrorCode::Internal,
                format!("cannot read launcher credentials: {error}"),
                None,
            );
            let _ = write_json_line(&mut stream, &response);
            return;
        }
    };
    let response = if request.method != RpcMethod::RegisterSelf {
        rpc_failure(
            request.request_id,
            RpcErrorCode::PermissionDenied,
            "launch socket only accepts register_self",
            None,
        )
    } else if let Err(error) = validate_version(request.version) {
        rpc_failure(
            request.request_id,
            RpcErrorCode::UnsupportedVersion,
            error.to_string(),
            None,
        )
    } else {
        let pid = match u32::try_from(credentials.pid()) {
            Ok(pid) => pid,
            Err(_) => {
                let response = rpc_failure(
                    request.request_id,
                    RpcErrorCode::InvalidRequest,
                    "launcher peer PID is invalid",
                    None,
                );
                let _ = write_json_line(&mut stream, &response);
                return;
            }
        };
        match runtime.register_self(
            pid,
            request.params.scope.as_deref().unwrap_or("default"),
            request.params.group.as_deref().unwrap_or(""),
            credentials.uid(),
        ) {
            Ok(result) => rpc_success(
                request.request_id,
                RpcResult {
                    response: Some(Response {
                        ok: true,
                        seeded: Some(result.seeded),
                        domain: Some(result.domain),
                        ..Response::default()
                    }),
                    revision: runtime.current_revision().ok(),
                    ..RpcResult::default()
                },
            ),
            Err(error) => runtime_rpc_failure(request.request_id, error),
        }
    };
    let _ = write_json_line(&mut stream, &response);
}

fn dispatch_rpc(
    runtime: &Runtime,
    hub: &EventHub,
    request: RpcRequest,
    peer_uid: u32,
    peer_pid: Option<u32>,
    gateway_uid: Option<u32>,
    role: SocketRole,
) -> RpcResponse {
    if let Err(error) = validate_version(request.version) {
        return rpc_failure(
            request.request_id,
            RpcErrorCode::UnsupportedVersion,
            error.to_string(),
            None,
        );
    }
    let request_id = request.request_id;
    let params = request.params;
    // The socket role ACL runs ahead of any uid-based privilege check.
    if !role_allows(role, &request.method) {
        return rpc_failure(
            request_id,
            RpcErrorCode::PermissionDenied,
            format!(
                "method {:?} is not allowed on the {role:?} socket",
                request.method
            ),
            None,
        );
    }
    match request.method {
        RpcMethod::RegisterSelf => rpc_failure(
            request_id,
            RpcErrorCode::PermissionDenied,
            "register_self is only accepted on the launch socket",
            None,
        ),
        RpcMethod::AttachSelf => {
            let Some(pid) = peer_pid else {
                return rpc_failure(
                    request_id,
                    RpcErrorCode::Internal,
                    "cannot determine peer pid",
                    None,
                );
            };
            let Some(group) = params
                .policy_group
                .as_deref()
                .filter(|group| !group.is_empty())
            else {
                return rpc_failure(
                    request_id,
                    RpcErrorCode::InvalidRequest,
                    "attach_self requires params.policy_group",
                    None,
                );
            };
            // The pid always comes from SO_PEERCRED; any client-supplied value is ignored.
            match runtime.attach_self(
                pid,
                group,
                params.instance_hint.as_deref(),
                params.seed,
                peer_uid,
            ) {
                Ok(result) => rpc_success(
                    request_id,
                    RpcResult {
                        response: Some(Response {
                            ok: true,
                            seeded: Some(result.seeded),
                            domain: Some(result.domain),
                            daemon_boot_id: runtime.boot_id().to_owned(),
                            hooks_healthy: Some(runtime.hooks_healthy()),
                            ..Response::default()
                        }),
                        revision: runtime.current_revision().ok(),
                        ..RpcResult::default()
                    },
                ),
                Err(error) => runtime_rpc_failure(request_id, error),
            }
        }
        RpcMethod::StatusSelf => {
            let Some(pid) = peer_pid else {
                return rpc_failure(
                    request_id,
                    RpcErrorCode::Internal,
                    "cannot determine peer pid",
                    None,
                );
            };
            match runtime.status_self(pid) {
                Ok(domain) => rpc_success(
                    request_id,
                    RpcResult {
                        response: Some(Response {
                            ok: true,
                            domains: domain.into_iter().collect(),
                            daemon_boot_id: runtime.boot_id().to_owned(),
                            hooks_healthy: Some(runtime.hooks_healthy()),
                            ..Response::default()
                        }),
                        revision: runtime.current_revision().ok(),
                        ..RpcResult::default()
                    },
                ),
                Err(error) => runtime_rpc_failure(request_id, error),
            }
        }
        RpcMethod::TreeSelf => {
            let Some(pid) = peer_pid else {
                return rpc_failure(
                    request_id,
                    RpcErrorCode::Internal,
                    "cannot determine peer pid",
                    None,
                );
            };
            match runtime.tree_self(pid) {
                Ok(tree) => rpc_success(
                    request_id,
                    RpcResult {
                        response: Some(Response {
                            ok: true,
                            trees: tree.into_iter().collect(),
                            daemon_boot_id: runtime.boot_id().to_owned(),
                            hooks_healthy: Some(runtime.hooks_healthy()),
                            ..Response::default()
                        }),
                        ..RpcResult::default()
                    },
                ),
                Err(error) => runtime_rpc_failure(request_id, error),
            }
        }
        RpcMethod::GetCapabilities => rpc_success(
            request_id,
            RpcResult {
                revision: runtime.current_revision().ok(),
                capabilities: vec![
                    "protocol.v1-legacy".into(),
                    "protocol.v2-jsonrpc".into(),
                    "scope.policy-binding".into(),
                    "launcher.peer-credentials".into(),
                    "dsh.attach-self".into(),
                    "dsh.socket-roles".into(),
                    "event.sequence".into(),
                    "intent.file".into(),
                    "intent.exec".into(),
                    "intent.network-ipv4".into(),
                    "intent.network-ipv6".into(),
                    "policy.atomic-bank".into(),
                    "policy.rollback".into(),
                    "policy.read-current".into(),
                    "policy.group-scoped".into(),
                ],
                ..RpcResult::default()
            },
        ),
        RpcMethod::GetPolicy => {
            if let Some(group) = params.group.as_deref().filter(|group| !group.is_empty()) {
                // Single-group read (any group incl. __base__ is readable; writes are restricted).
                match runtime.group_policy(group) {
                    Ok((yaml, group)) => rpc_success(
                        request_id,
                        RpcResult {
                            revision: Some(u64::from(group.version)),
                            policy_yaml: Some(yaml),
                            response: Some(Response {
                                ok: true,
                                groups: vec![group],
                                ..Response::default()
                            }),
                            ..RpcResult::default()
                        },
                    ),
                    Err(error) => runtime_rpc_failure(request_id, error),
                }
            } else {
                match runtime.current_policy_yaml() {
                    Ok(policy_yaml) => rpc_success(
                        request_id,
                        RpcResult {
                            revision: runtime.current_revision().ok(),
                            policy_yaml: Some(policy_yaml),
                            ..RpcResult::default()
                        },
                    ),
                    Err(error) => runtime_rpc_failure(request_id, error),
                }
            }
        }
        RpcMethod::Health | RpcMethod::GetMetrics | RpcMethod::ListScopes => {
            let response = dispatch(
                runtime,
                hub,
                legacy_request(Operation::Status),
                peer_uid,
                gateway_uid,
            );
            rpc_success(
                request_id,
                RpcResult {
                    response: Some(response),
                    revision: runtime.current_revision().ok(),
                    ..RpcResult::default()
                },
            )
        }
        RpcMethod::ListTrees => {
            let response = dispatch(
                runtime,
                hub,
                legacy_request(Operation::Tree),
                peer_uid,
                gateway_uid,
            );
            rpc_success(
                request_id,
                RpcResult {
                    response: Some(response),
                    revision: runtime.current_revision().ok(),
                    ..RpcResult::default()
                },
            )
        }
        RpcMethod::EvaluateIntent => {
            match runtime.evaluate_intents(params.group.as_deref().unwrap_or(""), &params.intents) {
                Ok(decisions) => rpc_success(
                    request_id,
                    RpcResult {
                        decisions,
                        revision: runtime.current_revision().ok(),
                        ..RpcResult::default()
                    },
                ),
                Err(error) => runtime_rpc_failure(request_id, error),
            }
        }
        RpcMethod::ValidatePolicy => {
            let Some(yaml) = params.policy_yaml.as_deref() else {
                return rpc_failure(
                    request_id,
                    RpcErrorCode::InvalidRequest,
                    "validate_policy requires params.policy_yaml",
                    None,
                );
            };
            if let Some(group) = params.group.as_deref().filter(|group| !group.is_empty()) {
                // Group fragment validation: compile-only dry run, no data-plane change.
                if role == SocketRole::Ui && !runtime.is_dsh_group_allowed(group) {
                    return rpc_failure(
                        request_id,
                        RpcErrorCode::PermissionDenied,
                        format!("policy group {group:?} is not editable on this socket"),
                        None,
                    );
                }
                match runtime.reload(
                    None,
                    Some(yaml),
                    None,
                    Some(group),
                    true,
                    params.expected_revision,
                ) {
                    Ok(result) => reload_rpc_success(runtime, request_id, result),
                    Err(error) => runtime_rpc_failure(request_id, error),
                }
            } else {
                match runtime.validate_policy_yaml(yaml) {
                    Ok(result) => reload_rpc_success(runtime, request_id, result),
                    Err(error) => runtime_rpc_failure(request_id, error),
                }
            }
        }
        RpcMethod::ApplyPolicy => {
            if let Some(group) = params.group.as_deref().filter(|group| !group.is_empty()) {
                // Delegated group-scoped apply: whitelisted DSH groups only.
                // Path selection keys on the group param (same as validate_policy) so a
                // privileged peer bridging the delegated surface — the daemon-spawned
                // censorguard-grpc child runs as root and shows peer_uid 0 on ui.sock —
                // still speaks the group protocol instead of the full-policy one.
                if role != SocketRole::Ui && !is_privileged(peer_uid, gateway_uid) {
                    return rpc_failure(
                        request_id,
                        RpcErrorCode::PermissionDenied,
                        "group-scoped apply_policy requires the delegated ui socket or root",
                        None,
                    );
                }
                if role == SocketRole::Ui && !runtime.is_dsh_group_allowed(group) {
                    return rpc_failure(
                        request_id,
                        RpcErrorCode::PermissionDenied,
                        format!("policy group {group:?} is not in the DSH self-serve whitelist"),
                        None,
                    );
                }
                let Some(yaml) = params.policy_yaml.as_deref() else {
                    return rpc_failure(
                        request_id,
                        RpcErrorCode::InvalidRequest,
                        "apply_policy requires params.policy_yaml",
                        None,
                    );
                };
                return match runtime.reload(
                    None,
                    Some(yaml),
                    None,
                    Some(group),
                    false,
                    params.expected_revision,
                ) {
                    Ok(result) => reload_rpc_success(runtime, request_id, result),
                    Err(error) => runtime_rpc_failure(request_id, error),
                };
            }
            // Full-policy apply (baseline + all groups): privileged peers only.
            if !is_privileged(peer_uid, gateway_uid) {
                return rpc_failure(
                    request_id,
                    RpcErrorCode::PermissionDenied,
                    "apply_policy requires root",
                    None,
                );
            }
            let (Some(yaml), Some(expected)) =
                (params.policy_yaml.as_deref(), params.expected_revision)
            else {
                return rpc_failure(
                    request_id,
                    RpcErrorCode::InvalidRequest,
                    "apply_policy requires policy_yaml and expected_revision",
                    None,
                );
            };
            match runtime.apply_policy_yaml(yaml, expected, params.idempotency_key.as_deref()) {
                Ok(result) => reload_rpc_success(runtime, request_id, result),
                Err(error) => runtime_rpc_failure(request_id, error),
            }
        }
        RpcMethod::RollbackPolicy => {
            if !is_privileged(peer_uid, gateway_uid) {
                return rpc_failure(
                    request_id,
                    RpcErrorCode::PermissionDenied,
                    "rollback_policy requires root",
                    None,
                );
            }
            let (Some(revision), Some(expected)) = (params.revision, params.expected_revision)
            else {
                return rpc_failure(
                    request_id,
                    RpcErrorCode::InvalidRequest,
                    "rollback_policy requires revision and expected_revision",
                    None,
                );
            };
            match runtime.rollback_policy(revision, expected, params.idempotency_key.as_deref()) {
                Ok(result) => reload_rpc_success(runtime, request_id, result),
                Err(error) => runtime_rpc_failure(request_id, error),
            }
        }
        RpcMethod::RebindScope => {
            if !is_privileged(peer_uid, gateway_uid) {
                return rpc_failure(
                    request_id,
                    RpcErrorCode::PermissionDenied,
                    "rebind_scope requires root",
                    None,
                );
            }
            let (Some(scope), Some(group)) = (params.scope.as_deref(), params.group.as_deref())
            else {
                return rpc_failure(
                    request_id,
                    RpcErrorCode::InvalidRequest,
                    "rebind_scope requires scope and group",
                    None,
                );
            };
            match runtime.rebind_scope(scope, group) {
                Ok(domain) => rpc_success(
                    request_id,
                    RpcResult {
                        response: Some(Response {
                            ok: true,
                            domain: Some(domain),
                            ..Response::default()
                        }),
                        revision: runtime.current_revision().ok(),
                        ..RpcResult::default()
                    },
                ),
                Err(error) => runtime_rpc_failure(request_id, error),
            }
        }
        RpcMethod::SetSwitches => rpc_failure(
            request_id,
            RpcErrorCode::PermissionDenied,
            "switches are configured in base.yaml daemon; restart daemon to apply",
            None,
        ),
        RpcMethod::CloseScope => rpc_failure(
            request_id,
            RpcErrorCode::InvalidRequest,
            "close_scope is not available until owner-token lifecycle is enabled",
            None,
        ),
    }
}

fn legacy_request(op: Operation) -> Request {
    Request {
        version: VERSION,
        op,
        pid: None,
        domain: None,
        seed: false,
        policy_file: None,
        policy_yaml: None,
        policy_source: None,
        group: None,
        rule: None,
        dry_run: false,
        enable_file: None,
        enable_exec: None,
        enable_net: None,
        audit_file: None,
        audit_exec: None,
        audit_net: None,
    }
}

fn reload_rpc_success(
    runtime: &Runtime,
    request_id: String,
    result: crate::runtime::ReloadResult,
) -> RpcResponse {
    rpc_success(
        request_id,
        RpcResult {
            revision: Some(u64::from(result.version)),
            response: Some(Response {
                ok: true,
                daemon_ready: runtime.ready(),
                reload_gen: result.generation,
                version: result.version,
                active_bank: result.active_bank,
                changed: result.changed,
                enable_file: result.enables[0],
                enable_exec: result.enables[1],
                enable_net: result.enables[2],
                audit_file: result.audits[0],
                audit_exec: result.audits[1],
                audit_net: result.audits[2],
                ..Response::default()
            }),
            ..RpcResult::default()
        },
    )
}

fn runtime_rpc_failure(request_id: String, error: RuntimeError) -> RpcResponse {
    let (code, current_revision) = match &error {
        RuntimeError::RevisionConflict { current, .. } => {
            (RpcErrorCode::RevisionConflict, Some(*current))
        }
        RuntimeError::Policy(_) => (RpcErrorCode::PolicyInvalid, None),
        RuntimeError::Kernel(censorguard_kernel::KernelError::TooManyPolicyGroups { .. }) => {
            (RpcErrorCode::PolicyCapacityExceeded, None)
        }
        RuntimeError::MissingGroup { .. } => (RpcErrorCode::UnknownGroup, None),
        RuntimeError::UnknownDomain(_) => (RpcErrorCode::UnknownScope, None),
        RuntimeError::DuplicateRoot(_) | RuntimeError::DomainBindingConflict(_) => {
            (RpcErrorCode::ScopeAlreadyRegistered, None)
        }
        RuntimeError::UnauthorizedPid { .. }
        | RuntimeError::UnauthorizedRoot { .. }
        | RuntimeError::GroupNotAllowed(_) => (RpcErrorCode::PermissionDenied, None),
        _ => (RpcErrorCode::Internal, None),
    };
    rpc_failure(request_id, code, error.to_string(), current_revision)
}

fn rpc_success(request_id: String, result: RpcResult) -> RpcResponse {
    RpcResponse {
        version: VERSION,
        request_id,
        ok: true,
        result: Some(result),
        error: None,
    }
}

fn rpc_failure(
    request_id: String,
    code: RpcErrorCode,
    message: impl Into<String>,
    current_revision: Option<u64>,
) -> RpcResponse {
    RpcResponse {
        version: VERSION,
        request_id,
        ok: false,
        result: None,
        error: Some(RpcError {
            code,
            message: message.into(),
            current_revision,
        }),
    }
}

fn dispatch(
    runtime: &Runtime,
    hub: &EventHub,
    request: Request,
    peer_uid: u32,
    gateway_uid: Option<u32>,
) -> Response {
    let mut response = dispatch_inner(runtime, hub, request, peer_uid, gateway_uid);
    // Readiness is independent of operation success. A mutation reply must not
    // expose Response::default()'s false as if it were a live health check.
    response.daemon_ready = runtime.ready();
    response
}

fn dispatch_inner(
    runtime: &Runtime,
    hub: &EventHub,
    request: Request,
    peer_uid: u32,
    gateway_uid: Option<u32>,
) -> Response {
    if request.op.requires_root() && !is_privileged(peer_uid, gateway_uid) {
        return failure(format!(
            "operation {:?} requires root; peer uid={peer_uid}",
            request.op
        ));
    }
    match request.op {
        Operation::Track => {
            let Some(pid) = request.pid else {
                return failure("track requires pid");
            };
            match runtime.track(
                pid,
                request.domain.as_deref().unwrap_or("default"),
                request.seed,
                peer_uid,
            ) {
                Ok(result) => Response {
                    ok: true,
                    seeded: Some(result.seeded),
                    domain: Some(result.domain),
                    ..Response::default()
                },
                Err(error) => failure(error.to_string()),
            }
        }
        Operation::Untrack => {
            let Some(pid) = request.pid else {
                return failure("untrack requires pid");
            };
            match runtime.untrack(pid, peer_uid) {
                Ok(()) => success(),
                Err(error) => failure(error.to_string()),
            }
        }
        Operation::Status => match (runtime.status(), runtime.trees(), runtime.policy_dump()) {
            (Ok(status), Ok(trees), Ok((_, groups, dns))) => {
                let events = hub.stats();
                Response {
                    ok: true,
                    daemon_ready: runtime.ready(),
                    failure_mode: Some(status.failure_mode),
                    self_protection: status.self_protection,
                    check_failures: status.check_failures,
                    roots: status.roots,
                    trees,
                    groups,
                    dns,
                    tracked: status.tracked,
                    pid_pending: status.pid_pending,
                    pid_generations: status.pid_generations,
                    pid_tracked_capacity: status.pid_tracked_capacity,
                    pid_pending_capacity: status.pid_pending_capacity,
                    pid_start_update_failures: status.pid_start_update_failures,
                    pid_tracked_update_failures: status.pid_tracked_update_failures,
                    pid_pending_update_failures: status.pid_pending_update_failures,
                    pid_pending_fallbacks: status.pid_pending_fallbacks,
                    scope_policy_lookup_failures: status.scope_policy_lookup_failures,
                    scopes: status.scopes,
                    scope_capacity: status.scope_capacity,
                    domains: status.domains,
                    bindings: status.bindings,
                    policy_snapshot_path: Some(status.policy_snapshot_path),
                    reload_gen: status.reload_generation,
                    version: status.version,
                    active_bank: status.active_bank,
                    enable_file: status.enables[0],
                    enable_exec: status.enables[1],
                    enable_net: status.enables[2],
                    audit_file: status.audits[0],
                    audit_exec: status.audits[1],
                    audit_net: status.audits[2],
                    last_reload_time_ms: status.last_reload_time_ms,
                    last_reload_error: status.last_reload_error,
                    event_kernel_dropped: events.kernel_dropped,
                    event_reader_dropped: events.reader_dropped,
                    event_subscriber_dropped: events.subscriber_dropped,
                    event_subscribers: events.subscribers,
                    daemon_boot_id: runtime.boot_id().to_owned(),
                    config_path: Some(runtime.config_path().display().to_string()),
                    hooks_healthy: Some(runtime.hooks_healthy()),
                    ..Response::default()
                }
            }
            (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => {
                failure(error.to_string())
            }
        },
        Operation::RuleAppend | Operation::RuleRemove => {
            let Some(rule) = request.rule.as_deref() else {
                return failure("rule append/remove requires rule");
            };
            match runtime.edit_rule(rule, request.op == Operation::RuleAppend) {
                Ok(()) => Response {
                    config_path: Some(runtime.config_path().display().to_string()),
                    ..success()
                },
                Err(error) => failure(error.to_string()),
            }
        }
        Operation::RuleApply => match runtime.apply_rules() {
            Ok(result) => Response {
                ok: true,
                reload_gen: result.generation,
                version: result.version,
                active_bank: result.active_bank,
                changed: result.changed,
                config_path: Some(runtime.config_path().display().to_string()),
                enable_file: result.enables[0],
                enable_exec: result.enables[1],
                enable_net: result.enables[2],
                audit_file: result.audits[0],
                audit_exec: result.audits[1],
                audit_net: result.audits[2],
                ..Response::default()
            },
            Err(error) => failure(error.to_string()),
        },
        Operation::Reload => match runtime.reload(
            request.policy_file.as_deref(),
            request.policy_yaml.as_deref(),
            request.policy_source.as_ref(),
            request.group.as_deref(),
            request.dry_run,
            None,
        ) {
            Ok(result) => Response {
                ok: true,
                reload_gen: result.generation,
                version: result.version,
                active_bank: result.active_bank,
                changed: result.changed,
                enable_file: result.enables[0],
                enable_exec: result.enables[1],
                enable_net: result.enables[2],
                audit_file: result.audits[0],
                audit_exec: result.audits[1],
                audit_net: result.audits[2],
                ..Response::default()
            },
            Err(error) => failure(error.to_string()),
        },
        Operation::Bind => {
            let Some(domain) = request.domain.as_deref() else {
                return failure("bind requires domain");
            };
            let Some(group) = request.group.as_deref() else {
                return failure("bind requires group");
            };
            match runtime.bind_domain(domain, group, request.dry_run) {
                Ok(result) => Response {
                    ok: true,
                    reload_gen: result.generation,
                    version: result.version,
                    active_bank: result.active_bank,
                    changed: result.changed,
                    enable_file: result.enables[0],
                    enable_exec: result.enables[1],
                    enable_net: result.enables[2],
                    audit_file: result.audits[0],
                    audit_exec: result.audits[1],
                    audit_net: result.audits[2],
                    ..Response::default()
                },
                Err(error) => failure(error.to_string()),
            }
        }
        Operation::PolicyDump => match runtime.policy_dump() {
            Ok((switches, groups, dns)) => Response {
                ok: true,
                groups,
                enable_file: switches.enables[0],
                enable_exec: switches.enables[1],
                enable_net: switches.enables[2],
                audit_file: switches.audits[0],
                audit_exec: switches.audits[1],
                audit_net: switches.audits[2],
                dns,
                ..Response::default()
            },
            Err(error) => failure(error.to_string()),
        },
        Operation::SetSwitches => {
            failure("switches are configured in base.yaml daemon; restart daemon to apply")
        }
        Operation::Unattach => match request.pid {
            Some(pid) => match runtime.unattach(pid, peer_uid) {
                Ok(()) => success(),
                Err(error) => failure(error.to_string()),
            },
            None => failure("unattach requires pid"),
        },
        Operation::Remove => match request.group.as_deref() {
            Some(group) => match runtime.remove_policy(request.domain.as_deref(), group) {
                Ok(result) => Response {
                    ok: true,
                    version: result.version,
                    reload_gen: result.generation,
                    active_bank: result.active_bank,
                    changed: result.changed,
                    ..Response::default()
                },
                Err(error) => failure(error.to_string()),
            },
            None => failure("remove requires policy group"),
        },
        Operation::DaemonReload => match runtime
            .validate_config_path(request.policy_file.as_deref())
            .and_then(|()| runtime.request_restart())
        {
            Ok(()) => Response {
                daemon_boot_id: runtime.boot_id().to_owned(),
                ..success()
            },
            Err(error) => failure(error.to_string()),
        },
        Operation::DaemonStop => match runtime.request_stop() {
            Ok(()) => Response {
                daemon_boot_id: runtime.boot_id().to_owned(),
                ..success()
            },
            Err(error) => failure(error.to_string()),
        },
        Operation::Tree => match runtime.trees() {
            Ok(trees) => Response {
                ok: true,
                trees,
                ..Response::default()
            },
            Err(error) => failure(error.to_string()),
        },
    }
}

fn is_privileged(peer_uid: u32, gateway_uid: Option<u32>) -> bool {
    peer_uid == 0 || gateway_uid == Some(peer_uid)
}

fn success() -> Response {
    Response {
        ok: true,
        ..Response::default()
    }
}

fn failure(message: impl Into<String>) -> Response {
    Response {
        ok: false,
        error: Some(message.into()),
        ..Response::default()
    }
}

/// A unique private directory that stages a socket until it is published.
///
/// The listener socket is bound inside a freshly created 0700 directory and
/// only renamed onto the configured path after its ownership and permission
/// bits have been tightened. Connecting to a pathname Unix socket requires
/// search permission on every parent directory, so while the socket lives
/// inside the staging directory no other local user can reach it — no matter
/// how permissive the process umask is.
struct StagingDir {
    path: PathBuf,
}

static STAGING_SEQUENCE: AtomicU64 = AtomicU64::new(0);

impl StagingDir {
    fn create(parent: &Path) -> io::Result<Self> {
        for _ in 0..32 {
            let sequence = STAGING_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(".cg-{}-{sequence}", std::process::id()));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "unable to allocate a unique staging directory under {}",
                parent.display()
            ),
        ))
    }

    fn socket_path(&self) -> PathBuf {
        self.path.join("socket")
    }

    /// Best-effort cleanup; the socket may already have been renamed away.
    fn remove(&self) {
        let _ = fs::remove_file(self.socket_path());
        let _ = fs::remove_dir(&self.path);
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        self.remove();
    }
}

/// Atomically publishes the staged socket onto its configured path.
///
/// RENAME_NOREPLACE guarantees the configured path either does not exist yet
/// and receives the fully configured socket, or already exists and is left
/// untouched (the rename fails instead of overwriting a concurrent file).
fn publish_staged_socket(staged: &Path, target: &Path) -> io::Result<()> {
    renameat2(
        AT_FDCWD,
        staged,
        AT_FDCWD,
        target,
        RenameFlags::RENAME_NOREPLACE,
    )
    .map_err(io::Error::from)
}

fn listen(path: &Path, socket_group: Option<Gid>, mode: u32) -> Result<UnixListener, io::Error> {
    // Publishing via rename must not accept a target clients cannot connect to.
    SocketAddr::from_pathname(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "socket has no parent"))?;
    fs::create_dir_all(parent)?;
    validate_socket_parent(parent)?;
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => {
            crate::lifecycle::ensure_socket_unused(path)?;
            fs::remove_file(path)?;
        }
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("refusing to replace non-socket path {}", path.display()),
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    // Bind inside the 0700 staging directory: unlike the previous bind-then-
    // chmod sequence, the socket is unreachable by other local users from the
    // moment it appears, even under a permissive umask such as 0000.
    let staging = StagingDir::create(parent)?;
    let staged_socket = staging.socket_path();
    let listener = if SocketAddr::from_pathname(&staged_socket).is_ok() {
        UnixListener::bind(&staged_socket)?
    } else {
        // Keep the private directory without exceeding sun_path or changing cwd.
        let directory = fs::File::open(&staging.path)?;
        UnixListener::bind(format!("/proc/self/fd/{}/socket", directory.as_raw_fd()))?
    };
    let configured = socket_group
        .map_or(Ok(()), |gid| {
            chown(&staged_socket, None, Some(gid)).map_err(io::Error::from)
        })
        .and_then(|()| fs::set_permissions(&staged_socket, fs::Permissions::from_mode(mode)))
        .and_then(|()| publish_staged_socket(&staged_socket, path));
    if let Err(error) = configured {
        drop(listener);
        return Err(error);
    }
    Ok(listener)
}

pub(crate) fn validate_socket_parent(parent: &Path) -> Result<(), io::Error> {
    let metadata = fs::symlink_metadata(parent)?;
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("socket parent is not a directory: {}", parent.display()),
        ));
    }
    let expected_uid = geteuid().as_raw();
    let writable_by_others = metadata.mode() & 0o022 != 0;
    if metadata.uid() != expected_uid || writable_by_others {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "socket parent must be owned by uid {expected_uid} and not writable by group/other: {}",
                parent.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{SocketRole, is_privileged, listen, publish_staged_socket, role_allows};
    use censorguard_common::protocol::RpcMethod;
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use std::os::unix::net::UnixStream;

    #[test]
    fn only_root_or_the_explicit_gateway_uid_is_privileged() {
        assert!(is_privileged(0, None));
        assert!(is_privileged(1001, Some(1001)));
        assert!(!is_privileged(1002, Some(1001)));
        assert!(!is_privileged(1001, None));
    }

    #[test]
    fn dsh_socket_only_serves_self_ops() {
        for method in [
            RpcMethod::AttachSelf,
            RpcMethod::StatusSelf,
            RpcMethod::TreeSelf,
        ] {
            assert!(role_allows(SocketRole::Dsh, &method));
            assert!(!role_allows(SocketRole::Admin, &method));
            assert!(!role_allows(SocketRole::Ui, &method));
        }
        for method in [
            RpcMethod::ApplyPolicy,
            RpcMethod::Health,
            RpcMethod::RegisterSelf,
        ] {
            assert!(!role_allows(SocketRole::Dsh, &method));
        }
    }

    #[test]
    fn ui_socket_serves_reads_and_group_policy_writes() {
        for method in [
            RpcMethod::Health,
            RpcMethod::GetCapabilities,
            RpcMethod::GetMetrics,
            RpcMethod::ListScopes,
            RpcMethod::ListTrees,
            RpcMethod::GetPolicy,
            RpcMethod::ValidatePolicy,
            RpcMethod::ApplyPolicy,
        ] {
            assert!(role_allows(SocketRole::Ui, &method));
        }
        for method in [
            RpcMethod::RollbackPolicy,
            RpcMethod::RebindScope,
            RpcMethod::EvaluateIntent,
            RpcMethod::AttachSelf,
            RpcMethod::RegisterSelf,
        ] {
            assert!(!role_allows(SocketRole::Ui, &method));
        }
        assert!(role_allows(SocketRole::Admin, &RpcMethod::ApplyPolicy));
        assert!(role_allows(SocketRole::Admin, &RpcMethod::EvaluateIntent));
        assert!(!role_allows(SocketRole::Admin, &RpcMethod::RegisterSelf));
    }

    #[test]
    fn listen_publishes_socket_with_requested_permissions_and_no_staging_leftovers()
    -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("ctl.sock");
        let listener = listen(&path, None, 0o600)?;

        let metadata = std::fs::symlink_metadata(&path)?;
        assert!(metadata.file_type().is_socket());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);

        // The published socket must accept connections from local clients.
        let peer = UnixStream::connect(&path)?;
        drop(peer);
        drop(listener);

        // Only the published socket may remain; every staging directory must
        // have been cleaned up even on the success path.
        for entry in std::fs::read_dir(directory.path())? {
            let name = entry?
                .file_name()
                .into_string()
                .map_err(|_| std::io::Error::other("non-UTF8 directory entry"))?;
            assert_eq!(name, "ctl.sock");
        }
        Ok(())
    }

    #[test]
    fn publish_staged_socket_keeps_listener_usable_at_target_path() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let staged = directory.path().join(".cg-staged");
        std::fs::create_dir(&staged)?;
        let staged_socket = staged.join("socket");
        let listener = std::os::unix::net::UnixListener::bind(&staged_socket)?;
        let target = directory.path().join("ctl.sock");

        publish_staged_socket(&staged_socket, &target)?;

        // Connecting through the published path must reach the same listener.
        let peer = UnixStream::connect(&target)?;
        let _accepted = listener.accept()?;
        drop(peer);
        assert!(!staged_socket.exists());
        Ok(())
    }

    #[test]
    fn publish_staged_socket_never_overwrites_a_concurrent_file() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let staged = directory.path().join(".cg-staged");
        std::fs::create_dir(&staged)?;
        let staged_socket = staged.join("socket");
        let listener = std::os::unix::net::UnixListener::bind(&staged_socket)?;
        let target = directory.path().join("ctl.sock");
        std::fs::write(&target, b"concurrent file")?;

        let result = publish_staged_socket(&staged_socket, &target);

        assert_eq!(
            result.err().map(|error| error.kind()),
            Some(std::io::ErrorKind::AlreadyExists),
        );
        assert_eq!(std::fs::read(&target)?, b"concurrent file");
        drop(listener);
        Ok(())
    }

    #[test]
    fn listen_preserves_maximum_length_socket_paths_and_group() -> std::io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let directory = tempfile::tempdir_in("/tmp")?;
        let padding =
            107 - directory.path().as_os_str().as_encoded_bytes().len() - "/ctl.sock".len() - 1;
        let parent = directory.path().join("p".repeat(padding));
        std::fs::create_dir(&parent)?;
        let path = parent.join("ctl.sock");
        assert_eq!(path.as_os_str().as_encoded_bytes().len(), 107);
        let group = nix::unistd::getegid();
        let listener = listen(&path, Some(group), 0o660)?;
        let _peer = UnixStream::connect(&path)?;
        listener.accept()?;
        let metadata = std::fs::metadata(&path)?;
        assert_eq!(metadata.permissions().mode() & 0o777, 0o660);
        assert_eq!(metadata.gid(), group.as_raw());
        assert_eq!(std::fs::read_dir(&parent)?.count(), 1);
        Ok(())
    }

    #[test]
    fn listen_rejects_unconnectable_target_without_leftovers() -> std::io::Result<()> {
        let directory = tempfile::tempdir_in("/tmp")?;
        let basename_len = 108 - directory.path().as_os_str().as_encoded_bytes().len() - 1;
        let path = directory.path().join("s".repeat(basename_len));
        assert_eq!(path.as_os_str().as_encoded_bytes().len(), 108);
        assert!(listen(&path, None, 0o600).is_err());
        assert_eq!(std::fs::read_dir(directory.path())?.count(), 0);
        Ok(())
    }
}
