use super::*;
use bkpr_protocol::{administration as admin, wire::administration_legacy as legacy};
use std::os::unix::net::UnixStream;

/// Default bound for each administration exchange, including an ordinary stop.
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(10);

fn connect(socket: &Path) -> Result<UnixStream> {
    validate_endpoint_socket(socket)?;
    let stream = UnixStream::connect(socket).context("connecting to selected shutdown endpoint")?;
    stream.set_read_timeout(Some(EXCHANGE_TIMEOUT))?;
    stream.set_write_timeout(Some(EXCHANGE_TIMEOUT))?;
    Ok(stream)
}

fn inspect(socket: &Path) -> Result<admin::Response> {
    let mut stream = connect(socket)?;
    admin::write_request(&mut stream, &admin::Request::Inspect {})?;
    admin::read_response(&mut stream)
}

fn stop(
    mut stream: UnixStream,
    identity: admin::Identity,
    timeout: Duration,
) -> Result<serde_json::Value> {
    stream.set_read_timeout(Some(timeout))?;
    admin::write_request(&mut stream, &admin::Request::Stop { expected: identity })
        .context("shutdown outcome unknown after dispatch; do not replay automatically")?;
    match admin::read_response(&mut stream)
        .context("shutdown outcome unknown after dispatch; do not replay automatically")?
    {
        admin::Response::Stopped {} => Ok(serde_json::json!({"stopped":true})),
        admin::Response::Rejected { error } => bail!("shutdown rejected: {error}"),
        _ => bail!("unexpected shutdown reply; outcome unknown, do not replay automatically"),
    }
}

/// Exact endpoint identity, read through frozen administration or a legacy native family.
pub(super) enum Observed {
    /// Frozen administration identity.
    Native(admin::Identity),
    /// A legacy native endpoint's info object and its wire family.
    Legacy {
        family: u32,
        info: serde_json::Value,
    },
}

/// Observe one endpoint's identity without mutating it. `legacy_key` selects the
/// legacy info object (`session` or `daemon`) when administration is unavailable.
pub(super) fn observe(socket: &Path, legacy_key: &str) -> Result<Observed> {
    match inspect(socket) {
        Ok(admin::Response::Identified { identity }) => Ok(Observed::Native(identity)),
        Ok(admin::Response::Rejected { error }) => bail!("shutdown inspection rejected: {error}"),
        Ok(_) => bail!("endpoint did not identify itself before shutdown"),
        Err(error) => {
            let Some(admin::NativeFamily(family)) = error.downcast_ref::<admin::NativeFamily>()
            else {
                return Err(error);
            };
            let family = *family;
            let (operation, role) = if legacy_key == "daemon" {
                (legacy::Operation::DaemonInfo, "host daemon")
            } else {
                (legacy::Operation::SessionInfo, "session")
            };
            let mut observation = connect(socket)?;
            let result = legacy_request(&mut observation, family, operation)?;
            let info = result
                .get(legacy_key)
                .with_context(|| format!("selected endpoint is not a {role}"))?
                .clone();
            Ok(Observed::Legacy { family, info })
        }
    }
}

/// Persistent session and owning host identities served by a session endpoint.
pub(super) fn session_identity(observed: &Observed) -> Result<(String, String)> {
    match observed {
        Observed::Native(admin::Identity::Session {
            daemon_id,
            session_id,
            ..
        }) => Ok((session_id.clone(), daemon_id.clone())),
        Observed::Native(admin::Identity::Host { .. }) => {
            bail!("selected endpoint is a host; use bkpr daemon stop explicitly")
        }
        Observed::Legacy { info, .. } => Ok((
            required_identity(info, "session_id")?,
            required_identity(info, "daemon_id")?,
        )),
    }
}

fn legacy_request(
    stream: &mut UnixStream,
    family: u32,
    operation: legacy::Operation,
) -> Result<serde_json::Value> {
    let frame = legacy::encode_request(family, &operation)?;
    let mutating = matches!(
        operation,
        legacy::Operation::Shutdown | legacy::Operation::DaemonShutdown { .. }
    );
    let exchange = (|| {
        stream.write_all(&frame)?;
        legacy::read_response(stream, family)
    })();
    match exchange {
        Err(error) if mutating && !error.is::<legacy::Rejected>() => {
            Err(error
                .context("shutdown outcome unknown after dispatch; do not replay automatically"))
        }
        result => result,
    }
}

fn required_identity(value: &serde_json::Value, key: &str) -> Result<String> {
    let value = value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .with_context(|| format!("shutdown endpoint omitted {key}"))?;
    ensure!(!value.is_empty(), "shutdown endpoint returned empty {key}");
    Ok(value.to_owned())
}

fn expected_session(paths: &LocalPaths) -> Result<Option<StoredSession>> {
    if let Some(name) = &paths.name {
        ensure!(
            named_directories(paths, false)?,
            "named session directories are absent"
        );
        let stored =
            read_manifest(&paths.state_root)?.context("named session has no identity manifest")?;
        ensure!(
            &stored.name == name,
            "stored session name does not match selected name"
        );
        Ok(Some(stored))
    } else {
        Ok(None)
    }
}

/// Stop one exact named or explicitly selected session, never its host.
pub(super) fn stop_session(paths: &LocalPaths) -> Result<serde_json::Value> {
    let expected = expected_session(paths)?;
    // Connect the mutation socket before observation: a legacy listener replaced
    // between the requests cannot redirect this connection into its successor.
    let mut pinned = connect(&paths.socket)?;
    let observed =
        observe(&paths.socket, "session").context("cannot inspect selected shutdown endpoint")?;
    let (session_id, _) = session_identity(&observed)?;
    if let Some(expected) = expected {
        let name_matches = match &observed {
            Observed::Legacy { info, .. } => required_identity(info, "name")? == expected.name,
            Observed::Native(_) => true,
        };
        ensure!(
            name_matches && session_id == expected.session_id,
            "live session identity does not match selected named session"
        );
    }
    match observed {
        Observed::Native(identity) => stop(pinned, identity, EXCHANGE_TIMEOUT),
        Observed::Legacy { family, .. } => {
            legacy_request(&mut pinned, family, legacy::Operation::Shutdown)
        }
    }
}

/// Stop the explicitly selected host incarnation and all its sessions.
pub(super) fn stop_host(host: &HostPaths) -> Result<serde_json::Value> {
    stop_host_prepared(host, EXCHANGE_TIMEOUT, |_| Ok(()))
}

/// Stop the selected host after `prepare` accepts its observed incarnation.
///
/// `prepare` runs on the pinned connection's observation before dispatch; its
/// error aborts without a stop effect. `timeout` bounds the wait for the reply.
pub(super) fn stop_host_prepared(
    host: &HostPaths,
    timeout: Duration,
    prepare: impl FnOnce(&str) -> Result<()>,
) -> Result<serde_json::Value> {
    let mut pinned = connect(&host.socket)?;
    let observed = observe(&host.socket, "daemon")
        .context("cannot inspect selected host shutdown endpoint")?;
    match observed {
        Observed::Native(identity) => {
            let admin::Identity::Host { daemon_id } = &identity else {
                bail!("selected endpoint is not a host daemon");
            };
            prepare(daemon_id)?;
            stop(pinned, identity, timeout)
        }
        Observed::Legacy { family, info } => {
            let daemon_id = required_identity(&info, "daemon_id")?;
            prepare(&daemon_id)?;
            pinned.set_read_timeout(Some(timeout))?;
            legacy_request(
                &mut pinned,
                family,
                legacy::Operation::DaemonShutdown { daemon_id },
            )
        }
    }
}

/// Read the selected host's incarnation without a native-family requirement.
pub(super) fn host_identity(socket: &Path) -> Result<String> {
    match observe(socket, "daemon")? {
        Observed::Native(admin::Identity::Host { daemon_id }) => Ok(daemon_id),
        Observed::Native(_) => bail!("selected endpoint is not a host daemon"),
        Observed::Legacy { info, .. } => required_identity(&info, "daemon_id"),
    }
}
