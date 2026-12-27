use crate::reason::readable;
use anyhow::{Context, Result, anyhow, ensure};
use bkpr_foreground_transport::{AuthorityChanged, SecureSigner, UserIdentity, p256_public_key};
use jni::{
    Env, JValue, jni_sig, jni_str,
    objects::{JByteArray, JObject, JString},
    strings::JNIStr,
    vm::JavaVM,
};
use std::{
    fmt, fs,
    io::ErrorKind,
    path::PathBuf,
    sync::{Arc, Mutex},
};

// One identity in this app's AndroidKeyStore namespace. Changing it orphans enrolled devices.
const ALIAS: &str = "bkpr.foreground-lab.ssh.p256.v1";
const EXPORT: &str = "device.pub";
const PROVIDER: &str = "AndroidKeyStore";
// The Android host is single-process. Serialize the alias check and generation, and
// prevent Forget/recreate from racing a signature for the old public key.
static ALIAS_OPERATION: Mutex<()> = Mutex::new(());

/// Android could not distinguish an absent key from a failed lookup; its public export remains.
#[derive(Debug)]
pub struct UnconfirmedKeyAbsence;

impl fmt::Display for UnconfirmedKeyAbsence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "Android Keystore could not confirm the device key is absent; the public export was preserved",
        )
    }
}

impl std::error::Error for UnconfirmedKeyAbsence {}

/// The app-local SSH identity. Run keystore operations on a worker.
#[derive(Clone)]
pub struct DeviceKeys {
    vm: JavaVM,
    files: PathBuf,
}

/// Public enrollment metadata and a signer bound to this exact public key.
pub struct DeviceKey {
    signer: Arc<DeviceSigner>,
    public_line: String,
    fingerprint: String,
}

impl DeviceKeys {
    /// Use the app's VM and private `files` directory without doing any key I/O.
    pub fn new(vm: JavaVM, files: PathBuf) -> Self {
        Self { vm, files }
    }

    fn read(&self) -> Result<Option<DeviceKey>> {
        self.with_store("Load Android device key", read_public_key)?
            .map(|spki| self.device_key(spki))
            .transpose()
    }

    /// Publish the public `authorized_keys` line as `device.pub` in the private files directory.
    fn export(&self, key: DeviceKey) -> Result<DeviceKey> {
        let temporary = self.files.join("device.pub.new");
        fs::write(&temporary, &key.public_line).context("Could not export device public key")?;
        fs::rename(temporary, self.files.join(EXPORT))
            .context("Could not publish device public key")?;
        Ok(key)
    }

    /// Read and export the existing identity, or remove a stale export once absence is confirmed.
    /// Returns [`UnconfirmedKeyAbsence`] on legacy devices if the key might still exist.
    pub fn load(&self) -> Result<Option<DeviceKey>> {
        self.with_store("Load Android device key", |env, store, alias| {
            if let Some(spki) = read_public_key(env, store, alias)? {
                return self.export(self.device_key(spki)?).map(Some);
            }
            // Before Keystore2, getKey can return null on service failure as well as absence.
            // Keep the export until the user explicitly confirms deletion of the identity.
            let sdk = env
                .get_static_field(
                    jni_str!("android/os/Build$VERSION"),
                    jni_str!("SDK_INT"),
                    jni_sig!("I"),
                )?
                .i()?;
            if sdk >= 31 {
                self.remove_export()?;
            } else if self
                .files
                .join(EXPORT)
                .try_exists()
                .context("Could not check the device public key export")?
            {
                return Err(UnconfirmedKeyAbsence.into());
            }
            Ok(None)
        })
    }

    /// A transport identity for the exact key with this fingerprint.
    pub fn identity(&self, fingerprint: &str) -> Result<UserIdentity> {
        let key = self.read()?.context("Device key no longer enrolled")?;
        ensure!(
            key.fingerprint() == fingerprint,
            AuthorityChanged("Device key changed; reopen the app before connecting")
        );
        Ok(key.identity())
    }

    /// Generate a signing-only P-256 identity. Refuses to replace an occupied alias.
    pub fn generate(&self) -> Result<DeviceKey> {
        self.with_store("Generate Android device key", |env, store, alias| {
            ensure!(
                private_key(env, store, alias)?.is_none(),
                "Android device key already exists"
            );
            generate_key_pair(env, alias)?;
            let spki = read_public_key(env, store, alias)?
                .context("Generated Android device key not found")?;
            self.export(self.device_key(spki)?)
        })
    }

    /// Delete only this app's identity and its export. An already absent identity is forgotten.
    pub fn forget(&self) -> Result<()> {
        self.with_store("Forget Android device key", |env, store, alias| {
            env.call_method(
                store,
                jni_str!("deleteEntry"),
                jni_sig!("(Ljava/lang/String;)V"),
                &[JValue::Object(alias)],
            )?
            .v()?;
            self.remove_export()
        })
    }

    fn remove_export(&self) -> Result<()> {
        match fs::remove_file(self.files.join(EXPORT)) {
            Err(error) if error.kind() != ErrorKind::NotFound => {
                Err(error).context("Could not remove the device public key export")
            }
            _ => Ok(()),
        }
    }

    fn with_store<T>(
        &self,
        operation: &'static str,
        action: impl for<'local> FnOnce(
            &mut Env<'local>,
            &JObject<'local>,
            &JString<'local>,
        ) -> Result<T>,
    ) -> Result<T> {
        let _guard = ALIAS_OPERATION
            .lock()
            .map_err(|_| anyhow!("Android device key operation lock poisoned"))?;
        // JNI scopes the local references and catches Java exceptions before returning.
        self.vm
            .attach_current_thread_for_scope(|env| {
                let provider = env.new_string(PROVIDER)?;
                let store = env
                    .call_static_method(
                        jni_str!("java/security/KeyStore"),
                        jni_str!("getInstance"),
                        jni_sig!("(Ljava/lang/String;)Ljava/security/KeyStore;"),
                        &[JValue::Object(&provider)],
                    )?
                    .l()?;
                env.call_method(
                    &store,
                    jni_str!("load"),
                    jni_sig!("(Ljava/security/KeyStore$LoadStoreParameter;)V"),
                    &[JValue::Object(&JObject::null())],
                )?
                .v()?;
                let alias = env.new_string(ALIAS)?;
                action(env, &store, &alias)
            })
            .map_err(readable)
            .context(operation)
    }

    fn device_key(&self, spki: Vec<u8>) -> Result<DeviceKey> {
        let key = p256_public_key(&spki)?;
        Ok(DeviceKey {
            signer: Arc::new(DeviceSigner {
                keys: self.clone(),
                spki,
            }),
            public_line: key.to_openssh()?,
            fingerprint: key.fingerprint(Default::default()).to_string(),
        })
    }
}

impl DeviceKey {
    /// OpenSSH authorized_keys line for out-of-band enrollment.
    pub fn public_line(&self) -> &str {
        &self.public_line
    }

    /// OpenSSH SHA-256 fingerprint of this device's public key.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    fn identity(&self) -> UserIdentity {
        UserIdentity::secure_signer(self.signer.clone())
    }
}

struct DeviceSigner {
    keys: DeviceKeys,
    spki: Vec<u8>,
}

impl SecureSigner for DeviceSigner {
    fn public_key_spki_der(&self) -> Result<Vec<u8>> {
        Ok(self.spki.clone())
    }

    fn sign_p256_der(&self, message: &[u8]) -> Result<Vec<u8>> {
        self.keys.with_store(
            "Sign SSH challenge with Android device key",
            |env, store, alias| {
                let private_key = private_key(env, store, alias)?
                    .context(AuthorityChanged("Android device key was forgotten"))?;
                ensure!(
                    public_key_spki(env, store, alias)? == self.spki,
                    AuthorityChanged("Android device key changed")
                );
                let algorithm = env.new_string("SHA256withECDSA")?;
                let signature = env
                    .call_static_method(
                        jni_str!("java/security/Signature"),
                        jni_str!("getInstance"),
                        jni_sig!("(Ljava/lang/String;)Ljava/security/Signature;"),
                        &[JValue::Object(&algorithm)],
                    )?
                    .l()?;
                env.call_method(
                    &signature,
                    jni_str!("initSign"),
                    jni_sig!("(Ljava/security/PrivateKey;)V"),
                    &[JValue::Object(&private_key)],
                )?
                .v()?;
                let message = env.byte_array_from_slice(message)?;
                env.call_method(
                    &signature,
                    jni_str!("update"),
                    jni_sig!("([B)V"),
                    &[JValue::Object(&message)],
                )?
                .v()?;
                encoded_bytes(env, &signature, jni_str!("sign"))
            },
        )
    }
}

fn generate_key_pair(env: &mut Env<'_>, alias: &JString<'_>) -> Result<()> {
    let algorithm = env.new_string("EC")?;
    let provider = env.new_string(PROVIDER)?;
    let generator = env
        .call_static_method(
            jni_str!("java/security/KeyPairGenerator"),
            jni_str!("getInstance"),
            jni_sig!("(Ljava/lang/String;Ljava/lang/String;)Ljava/security/KeyPairGenerator;"),
            &[JValue::Object(&algorithm), JValue::Object(&provider)],
        )?
        .l()?;
    let purpose = env
        .get_static_field(
            jni_str!("android/security/keystore/KeyProperties"),
            jni_str!("PURPOSE_SIGN"),
            jni_sig!("I"),
        )?
        .i()?;
    let builder = env.new_object(
        jni_str!("android/security/keystore/KeyGenParameterSpec$Builder"),
        jni_sig!("(Ljava/lang/String;I)V"),
        &[JValue::Object(alias), JValue::Int(purpose)],
    )?;
    let curve_name = env.new_string("secp256r1")?;
    let curve = env.new_object(
        jni_str!("java/security/spec/ECGenParameterSpec"),
        jni_sig!("(Ljava/lang/String;)V"),
        &[JValue::Object(&curve_name)],
    )?;
    env.call_method(
        &builder,
        jni_str!("setAlgorithmParameterSpec"),
        jni_sig!(
            "(Ljava/security/spec/AlgorithmParameterSpec;)Landroid/security/keystore/KeyGenParameterSpec$Builder;"
        ),
        &[JValue::Object(&curve)],
    )?;
    let sha256 = env.new_string("SHA-256")?;
    let digests = env.new_object_type_array::<JString>(1, &sha256)?;
    env.call_method(
        &builder,
        jni_str!("setDigests"),
        jni_sig!("([Ljava/lang/String;)Landroid/security/keystore/KeyGenParameterSpec$Builder;"),
        &[JValue::Object(&digests)],
    )?;
    let spec = env
        .call_method(
            &builder,
            jni_str!("build"),
            jni_sig!("()Landroid/security/keystore/KeyGenParameterSpec;"),
            &[],
        )?
        .l()?;
    env.call_method(
        &generator,
        jni_str!("initialize"),
        jni_sig!("(Ljava/security/spec/AlgorithmParameterSpec;)V"),
        &[JValue::Object(&spec)],
    )?
    .v()?;
    env.call_method(
        &generator,
        jni_str!("generateKeyPair"),
        jni_sig!("()Ljava/security/KeyPair;"),
        &[],
    )?;
    Ok(())
}

fn read_public_key(
    env: &mut Env<'_>,
    store: &JObject<'_>,
    alias: &JString<'_>,
) -> Result<Option<Vec<u8>>> {
    let Some(private) = private_key(env, store, alias)? else {
        return Ok(None);
    };
    let encoded = env
        .call_method(&private, jni_str!("getEncoded"), jni_sig!("()[B"), &[])?
        .l()?;
    ensure!(encoded.is_null(), "Android device key is exportable");
    Ok(Some(public_key_spki(env, store, alias)?))
}

fn private_key<'local>(
    env: &mut Env<'local>,
    store: &JObject<'_>,
    alias: &JString<'_>,
) -> Result<Option<JObject<'local>>> {
    // Keystore2's containsAlias also returns false after some service errors.
    // Read the key first so those errors are not mistaken for a vacant alias.
    let key = env
        .call_method(
            store,
            jni_str!("getKey"),
            jni_sig!("(Ljava/lang/String;[C)Ljava/security/Key;"),
            &[JValue::Object(alias), JValue::Object(&JObject::null())],
        )?
        .l()?;
    if key.is_null() {
        let exists = env
            .call_method(
                store,
                jni_str!("containsAlias"),
                jni_sig!("(Ljava/lang/String;)Z"),
                &[JValue::Object(alias)],
            )?
            .z()?;
        ensure!(!exists, "Android device key alias is not a private key");
        return Ok(None);
    }
    ensure!(
        env.is_instance_of(&key, jni_str!("java/security/PrivateKey"))?,
        "Android device key alias is not a private key"
    );
    Ok(Some(key))
}

fn public_key_spki(env: &mut Env<'_>, store: &JObject<'_>, alias: &JString<'_>) -> Result<Vec<u8>> {
    let cert = env
        .call_method(
            store,
            jni_str!("getCertificate"),
            jni_sig!("(Ljava/lang/String;)Ljava/security/cert/Certificate;"),
            &[JValue::Object(alias)],
        )?
        .l()?;
    ensure!(
        !cert.is_null(),
        "Android device key certificate unavailable"
    );
    let public = env
        .call_method(
            &cert,
            jni_str!("getPublicKey"),
            jni_sig!("()Ljava/security/PublicKey;"),
            &[],
        )?
        .l()?;
    encoded_bytes(env, &public, jni_str!("getEncoded"))
}

fn encoded_bytes(env: &mut Env<'_>, object: &JObject<'_>, method: &JNIStr) -> Result<Vec<u8>> {
    let encoded = env
        .call_method(object, method, jni_sig!("()[B"), &[])?
        .l()?;
    let bytes = env.cast_local::<JByteArray>(encoded)?;
    Ok(env.convert_byte_array(bytes)?)
}
