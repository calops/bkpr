use super::{
    AuthorityChanged, Config, HostPin, UserIdentity, UserKey, Zeroizing, authenticate_password,
    authenticate_publickey, connect_pinned, load_file_key, load_p256_signer, open_exec_channel,
};
use anyhow::{Context, Result, bail, ensure};
use russh::ChannelMsg;
use std::time::Duration;
use tokio::time::timeout;

const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_INSTALL_OUTPUT: usize = 8 * 1024;

// Only the key line is input. The account executes this fixed command in its
// own home without a PTY, Bkpr or elevated privileges. Use mkdir as a POSIX
// lock shared by enrollments, without touching an existing file's mode or inode.
// A duplicate with options is left alone too: do not widen its authorization.
const INSTALL: &str = r#"sh -c '# bkpr-device-key-enrollment-v1
set -eu
umask 077
export LC_ALL=C
IFS= read -r key || exit 2
case "$key" in
    "ssh-ed25519 "*|"ecdsa-sha2-nistp256 "*) ;;
    *) exit 2 ;;
esac
algorithm=${key%% *}
blob=${key#* }
case "$blob" in ""|*[!A-Za-z0-9+/=]*) exit 2 ;; esac
case "${HOME-}" in /*) ;; *) exit 3 ;; esac
cd "$HOME" || exit 3
[ ! -L .ssh ] || exit 3
if [ ! -d .ssh ]; then
    mkdir .ssh || [ -d .ssh ] || exit 3
fi
[ ! -L .ssh ] && [ -d .ssh ] || exit 3
cd .ssh || exit 3
lock=.bkpr-device-key-enrollment.lock
mkdir "$lock" || exit 4
trap "rmdir \"$lock\"" 0
trap "exit 4" HUP INT TERM
file=authorized_keys
[ ! -L "$file" ] || exit 3
if [ -e "$file" ]; then
    [ -f "$file" ] || exit 3
else
    (set -C; : > "$file") || exit 6
fi
found=$(awk -v algorithm="$algorithm" -v blob="$blob" "
    /^[[:blank:]]*#/ { next }
    { for (i = 1; i < NF; i++)
        if (\$i == algorithm && \$(i + 1) == blob) { print 1; exit }
    }
" "$file") || exit 5
[ -z "$found" ] || exit 0
separator=
if [ -s "$file" ]; then
    last=$(tail -c 1 "$file" && printf .) || exit 5
    separator="
"
    [ "$last" != "$separator." ] || separator=
fi
printf "%s%s\n" "$separator" "$key" >> "$file" || exit 6
'"#;

/// Offer the current device key to an existing account after authenticating
/// with a one-time password over a strictly pinned SSH connection.
///
/// This only updates the account's default `~/.ssh/authorized_keys`. Success
/// always proves a fresh pinned public-key-only login; the installer is never
/// retried, even when its outcome is ambiguous. Dropping this operation closes
/// its socket but cannot undo a write already made by the remote account.
pub async fn enroll_ssh_key(
    config: &Config,
    pin: &HostPin,
    identity: &UserIdentity,
    password: String,
) -> Result<()> {
    let password = Zeroizing::new(password);
    ensure!(!config.username.is_empty(), "SSH username is empty");
    ensure!(!password.is_empty(), "SSH password is empty");

    let (ssh, owned, line) = timeout(AUTH_TIMEOUT, async {
        let (mut ssh, owned) = connect_pinned(&config.address, *pin, None, true).await?;
        let mut key = match &identity.key {
            UserKey::Ed25519File(path) | UserKey::PinnedFile(path, _) => {
                load_file_key(identity, path)?.public_key().clone()
            }
            UserKey::SecureSigner(secure) => {
                let (key, signer) = load_p256_signer(identity, secure).await?;
                // A public-key refusal may precede the server's signature
                // challenge. Prove the local signer owns this key before upload.
                let mut challenge = b"bkpr device enrollment v1\0".to_vec();
                let offset = challenge.len();
                challenge.resize(offset + 32, 0);
                getrandom::fill(&mut challenge[offset..])
                    .map_err(|error| anyhow::anyhow!("obtaining SSH enrollment nonce: {error}"))?;
                signer.sign_verified(challenge).await?;
                key
            }
            UserKey::VisitPassword(_) => bail!("A password visit has no SSH device key"),
        };
        key.set_comment("");
        let mut line = key.to_openssh().context("encoding SSH device public key")?;
        line.push('\n');
        authenticate_password(&mut ssh, &config.username, password).await?;
        Ok::<_, anyhow::Error>((ssh, owned, line))
    })
    .await
    .context("Pinned SSH password connection timed out")??;

    let mut dispatched = false;
    let installed = timeout(INSTALL_TIMEOUT, async {
        let mut channel = open_exec_channel(&ssh, INSTALL, "SSH device key installer").await?;
        dispatched = true;
        channel
            .data_bytes(line.into_bytes())
            .await
            .context("sending SSH device public key")?;
        channel.eof().await.context("closing SSH installer input")?;
        collect_installer_exit(async || channel.wait().await).await
    })
    .await
    .context("SSH device key installer timed out")
    .and_then(|result| result);

    // Close the password socket synchronously, including after ambiguity, before
    // opening a completely separate connection with no password fallback.
    drop(owned);
    drop(ssh);
    if !dispatched {
        return installed;
    }

    let proof = timeout(AUTH_TIMEOUT, async {
        let (mut ssh, _owned) = connect_pinned(&config.address, *pin, None, true).await?;
        let result = authenticate_publickey(&mut ssh, &config.username, identity).await?;
        ensure!(
            result.success(),
            AuthorityChanged("Fresh SSH login with the device key was rejected")
        );
        Ok(())
    })
    .await
    .context("Fresh pinned SSH device-key login timed out")
    .and_then(|result| result);

    match installed {
        Ok(()) => proof.context(
            "The SSH installer reported success, but device-key access could not be verified",
        ),
        Err(error) => proof.with_context(|| {
            format!(
                "SSH key installation could not be confirmed ({error:#}); the command was not retried"
            )
        }),
    }
}

async fn collect_installer_exit(mut next: impl AsyncFnMut() -> Option<ChannelMsg>) -> Result<()> {
    let mut output = 0;
    let mut eof = false;
    let mut exit = None;
    loop {
        match next().await {
            Some(ChannelMsg::Data { data } | ChannelMsg::ExtendedData { ext: 1, data }) if !eof => {
                output += data.len();
                ensure!(
                    output <= MAX_INSTALL_OUTPUT,
                    "SSH installer output exceeds limit"
                );
            }
            Some(ChannelMsg::Eof) if !eof => eof = true,
            Some(ChannelMsg::ExitStatus { exit_status }) if exit.is_none() => {
                exit = Some(exit_status);
            }
            Some(ChannelMsg::WindowAdjusted { .. }) => {}
            Some(ChannelMsg::Close) => {
                let status = exit.context("SSH installer channel closed without exit status")?;
                ensure!(
                    status == 0,
                    "SSH device key installer exited with status {status}"
                );
                return Ok(());
            }
            Some(ChannelMsg::ExitSignal { .. }) => {
                bail!("SSH device key installer terminated by signal")
            }
            None => bail!("SSH connection lost before installer channel closure"),
            Some(_) => bail!("Unexpected SSH device key installer channel message"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn installer_requires_one_zero_exit_status_and_channel_close() {
        async fn collect(messages: Vec<ChannelMsg>) -> Result<()> {
            let mut messages = messages.into_iter();
            collect_installer_exit(async || messages.next()).await
        }

        let success = || ChannelMsg::ExitStatus { exit_status: 0 };
        assert!(
            collect(vec![success(), ChannelMsg::Eof, ChannelMsg::Close])
                .await
                .is_ok()
        );
        for messages in [
            vec![success()],
            vec![ChannelMsg::Close],
            vec![success(), success(), ChannelMsg::Close],
            vec![ChannelMsg::ExitStatus { exit_status: 3 }, ChannelMsg::Close],
        ] {
            assert!(collect(messages).await.is_err());
        }
    }
}
