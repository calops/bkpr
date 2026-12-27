use jni::errors::Error;

/// `error` as a user can read it: a Java exception's own message, without the stack trace that
/// only the device's log gets.
pub(crate) fn reason(error: &Error) -> String {
    let Error::CaughtJavaException { name, msg, .. } = error else {
        return error.to_string();
    };
    eprintln!("Android: {error}");
    match msg.lines().next() {
        Some(message) if !message.is_empty() => message.to_owned(),
        _ => name.clone(),
    }
}

/// `error`, with its [`reason`] in place of a JNI error.
pub(crate) fn readable(error: anyhow::Error) -> anyhow::Error {
    match error.downcast::<Error>() {
        Ok(error) => anyhow::Error::msg(reason(&error)),
        Err(error) => error,
    }
}
