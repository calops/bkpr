use anyhow::{Context, Result, anyhow, ensure};
use bkpr_foreground_runtime::{AuthorityChanged, SecureSigner, UserIdentity, p256_public_key};
use jni::{
    Env, JValue, jni_sig, jni_str,
    objects::{JByteArray, JObject, JString},
    strings::JNIStr,
    vm::JavaVM,
};
use slint::android::AndroidApp;
use std::sync::{Arc, Mutex};

// One identity in this app's AndroidKeyStore namespace, independent of the lab endpoint.
const ALIAS: &str = "bkpr.foreground-lab.ssh.p256.v1";
const PROVIDER: &str = "AndroidKeyStore";
// The Android host is single-process. Serialize the alias check and generation, and
// prevent Forget/recreate from racing a signature for the old public key.
static ALIAS_OPERATION: Mutex<()> = Mutex::new(());

/// The app-local foreground lab SSH identity. Run keystore operations on a worker.
#[derive(Clone)]
pub(super) struct DeviceKeys {
    vm: JavaVM,
}

/// Public enrollment metadata and a signer bound to this exact public key.
pub(super) struct DeviceKey {
    signer: Arc<DeviceSigner>,
    public_line: String,
    fingerprint: String,
}

impl DeviceKeys {
    /// Bridge to the app's VM without doing any key I/O or retaining the Activity.
    pub(super) fn new(app: &AndroidApp) -> Result<Self> {
        let vm = app.vm_as_ptr().cast::<jni::sys::JavaVM>();
        ensure!(!vm.is_null(), "Android app VM unavailable");
        // SAFETY: AndroidApp supplies the live, process-owned JNI VM. The wrapper
        // does not own it or borrow a thread-local Env.
        Ok(Self {
            vm: unsafe { JavaVM::from_raw(vm) },
        })
    }

    /// Read and validate the existing identity without creating or changing it.
    pub(super) fn load(&self) -> Result<Option<DeviceKey>> {
        self.with_store("Load Android device key", read_public_key)?
            .map(|spki| self.device_key(spki))
            .transpose()
    }

    /// Generate a signing-only P-256 identity. Refuses to replace an occupied alias.
    pub(super) fn generate(&self) -> Result<DeviceKey> {
        let spki = self.with_store("Generate Android device key", |env, store, alias| {
            ensure!(
                private_key(env, store, alias)?.is_none(),
                "Android device key already exists"
            );
            generate_key_pair(env, alias)?;
            read_public_key(env, store, alias)?.context("Generated Android device key not found")
        })?;
        self.device_key(spki)
    }

    /// Delete only this app's lab identity. An already absent identity is forgotten.
    pub(super) fn forget(&self) -> Result<()> {
        self.with_store("Forget Android device key", |env, store, alias| {
            env.call_method(
                store,
                jni_str!("deleteEntry"),
                jni_sig!("(Ljava/lang/String;)V"),
                &[JValue::Object(alias)],
            )?
            .v()?;
            Ok(())
        })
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
    pub(super) fn public_line(&self) -> &str {
        &self.public_line
    }

    /// OpenSSH SHA-256 fingerprint of this device's public key.
    pub(super) fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Make a transport identity without opening the keystore or signing on this thread.
    pub(super) fn identity(&self) -> UserIdentity {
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
