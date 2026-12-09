use crate::back::with_activity;
use anyhow::{Context, Result, ensure};
use bkpr_foreground_runtime::{ClipboardAccess, ClipboardPlatform};
use bkpr_protocol::{
    ClipboardContent, ClipboardLocation, ClipboardOperation, ClipboardRequest, ClipboardResponse,
    ClipboardResult, MAX_INPUT_BYTES,
};
use jni::{
    Env, JValue, jni_sig, jni_str,
    objects::{JByteArray, JObject, JObjectArray, JString},
};
use slint::android::AndroidApp;

const MAX_FORMATS: usize = 16;

/// Android standard-clipboard text and HTML; never coerces content-provider URIs.
pub(super) struct SystemClipboard(AndroidApp);

impl SystemClipboard {
    /// Bind this activity's clipboard without performing OS clipboard I/O.
    pub(super) fn new(app: &AndroidApp) -> Self {
        Self(app.clone())
    }
}

#[derive(Clone, Copy)]
enum Representation {
    Plain,
    Html,
}

impl Representation {
    fn mime(mime: &str) -> Option<Self> {
        match mime {
            "text/plain" | "text/plain;charset=utf-8" | "UTF8_STRING" => Some(Self::Plain),
            "text/html" => Some(Self::Html),
            _ => None,
        }
    }
    fn index(self) -> usize {
        match self {
            Self::Plain => 0,
            Self::Html => 1,
        }
    }
}

fn outcome(result: ClipboardResult) -> ClipboardResponse {
    ClipboardResponse {
        result,
        contents: Vec::new(),
        available: Vec::new(),
        remember: false,
    }
}

impl ClipboardPlatform for SystemClipboard {
    fn perform(
        &self,
        request: &ClipboardRequest,
        access: &ClipboardAccess,
    ) -> Result<ClipboardResponse> {
        ensure!(access.is_current(), "clipboard access revoked");
        if request.location != ClipboardLocation::Standard || request.paste_offer_id.is_some() {
            return Ok(outcome(ClipboardResult::Unsupported));
        }
        match &request.operation {
            ClipboardOperation::Write { contents } => {
                if contents.len() > MAX_FORMATS
                    || contents
                        .iter()
                        .map(|content| content.data.len())
                        .sum::<usize>()
                        > MAX_INPUT_BYTES
                {
                    return Ok(outcome(ClipboardResult::InvalidData));
                }
                let mut representations = [None, None];
                for content in contents {
                    let Some(kind) = Representation::mime(&content.mime) else {
                        return Ok(outcome(ClipboardResult::Unsupported));
                    };
                    let Ok(text) = std::str::from_utf8(&content.data) else {
                        return Ok(outcome(ClipboardResult::InvalidData));
                    };
                    let slot = &mut representations[kind.index()];
                    if slot.is_some_and(|previous| previous != text) {
                        return Ok(outcome(ClipboardResult::Unsupported));
                    }
                    *slot = Some(text);
                }
                let Some(plain) = representations[0] else {
                    return Ok(outcome(ClipboardResult::Unsupported));
                };
                with_activity(&self.0, |env, activity| -> Result<_> {
                    let plain = env.new_string(plain)?;
                    let html = representations[1]
                        .map(|text| env.new_string(text))
                        .transpose()?;
                    let mut formats = contents
                        .iter()
                        .map(|content| content.mime.as_str())
                        .collect::<Vec<_>>();
                    if !formats.contains(&"text/plain") {
                        formats.push("text/plain");
                    }
                    let names = string_array(env, &formats)?;
                    ensure!(
                        access.is_current(),
                        "clipboard write revoked before OS operation"
                    );
                    let no_html = JObject::null();
                    let html = html.as_ref().map(|html| html.as_ref()).unwrap_or(&no_html);
                    env.call_method(
                        activity,
                        jni_str!("clipboardReplace"),
                        jni_sig!("(Ljava/lang/String;Ljava/lang/String;[Ljava/lang/String;)V"),
                        &[
                            JValue::Object(plain.as_ref()),
                            JValue::Object(html),
                            JValue::Object(names.as_ref()),
                        ],
                    )?
                    .v()?;
                    ensure!(
                        access.is_current(),
                        "clipboard write completed after revocation; outcome unconfirmed"
                    );
                    Ok(outcome(ClipboardResult::Success))
                })
                .context("Android clipboard write")
            }
            ClipboardOperation::Read { mimes, list } => {
                with_activity(&self.0, |env, activity| -> Result<_> {
                    if mimes.len() > MAX_FORMATS {
                        return Ok(outcome(ClipboardResult::Unsupported));
                    }
                    ensure!(
                        access.is_current(),
                        "clipboard read revoked before OS operation"
                    );
                    let clip = env
                        .call_method(
                            activity,
                            jni_str!("clipboardSnapshot"),
                            jni_sig!("()Landroid/content/ClipData;"),
                            &[],
                        )?
                        .l()?;
                    if clip.is_null() {
                        return Ok(outcome(ClipboardResult::Denied));
                    }
                    let mut response = outcome(ClipboardResult::Success);
                    response.contents.reserve(mimes.len());
                    if *list {
                        let formats = env
                            .call_method(
                                activity,
                                jni_str!("clipboardFormats"),
                                jni_sig!("(Landroid/content/ClipData;)[Ljava/lang/String;"),
                                &[JValue::Object(&clip)],
                            )?
                            .l()?;
                        let formats = env.cast_local::<JObjectArray<JString>>(formats)?;
                        response.available.reserve(formats.len(env)?);
                        for index in 0..formats.len(env)? {
                            let mime = formats.get_element(env, index)?.try_to_string(env)?;
                            if Representation::mime(&mime).is_some() {
                                response.available.push(mime);
                            }
                        }
                    }
                    let mut attempted = [false; 2];
                    let mut retained = [None, None];
                    let mut total = 0;
                    for mime in mimes {
                        let Some(kind) = Representation::mime(mime) else {
                            continue;
                        };
                        let index = kind.index();
                        let data = if let Some(prior) = retained[index] {
                            let content: &ClipboardContent = &response.contents[prior];
                            ensure!(
                                content.data.len() <= MAX_INPUT_BYTES - total,
                                "clipboard read exceeds transfer limit"
                            );
                            content.data.clone()
                        } else if attempted[index] {
                            continue;
                        } else {
                            attempted[index] = true;
                            let encoded = env
                                .call_method(
                                    activity,
                                    jni_str!("clipboardRepresentation"),
                                    jni_sig!("(Landroid/content/ClipData;ZI)[B"),
                                    &[
                                        JValue::Object(&clip),
                                        JValue::Bool(index == 1),
                                        JValue::Int((MAX_INPUT_BYTES - total) as i32),
                                    ],
                                )?
                                .l()?;
                            if encoded.is_null() {
                                continue;
                            }
                            let encoded = env.cast_local::<JByteArray>(encoded)?;
                            let data = env.convert_byte_array(encoded)?;
                            ensure!(
                                data.len() <= MAX_INPUT_BYTES - total,
                                "clipboard read exceeds transfer limit"
                            );
                            retained[index] = Some(response.contents.len());
                            data
                        };
                        total += data.len();
                        response.contents.push(ClipboardContent {
                            mime: mime.clone(),
                            data,
                        });
                    }
                    ensure!(
                        access.is_current(),
                        "clipboard read revoked; contents discarded"
                    );
                    if response.contents.is_empty() && (!list || response.available.is_empty()) {
                        return Ok(outcome(ClipboardResult::Unsupported));
                    }
                    Ok(response)
                })
                .context("Android clipboard read")
            }
        }
    }
}

fn string_array<'a>(env: &mut Env<'a>, strings: &[&str]) -> jni::errors::Result<JObjectArray<'a>> {
    let array = env.new_object_array(
        strings.len() as i32,
        jni_str!("java/lang/String"),
        JObject::null(),
    )?;
    for (index, string) in strings.iter().enumerate() {
        let string = env.new_string(string)?;
        array.set_element(env, index, &string)?;
    }
    Ok(array)
}
