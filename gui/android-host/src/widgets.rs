use crate::{Bridge, reason::readable};
use anyhow::{Context, Result};
use bkpr_widget_client::{Launched, Launcher};
use jni::{
    Env, JValue, jni_sig, jni_str,
    objects::{JClass, JObject},
    refs::Global,
    vm::JavaVM,
};
use std::os::fd::{IntoRawFd, OwnedFd};

/// Longest wait to see a process dead. Its slot stays taken until it is.
const END_MILLIS: i64 = 2000;

// What `WidgetProcess.end` answers.
const DEAD: i32 = 0;
/// It never got a script or pipes. Its process may still come up, but can't be started.
const ABANDONED: i32 = 1;

/// Runs each chat widget in an isolated `WidgetService` of its own.
pub struct Widgets {
    vm: JavaVM,
    class: Global<JClass<'static>>,
    context: Global<JObject<'static>>,
}

impl Widgets {
    /// Find the Java side, without starting anything. It outlives the Activity.
    pub fn new(bridge: &Bridge) -> Result<Self> {
        let (class, context) = bridge
            .with(|env, object| -> jni::errors::Result<_> {
                let (class, context) =
                    Bridge::class(env, object, "dev.bkpr.android.WidgetProcess")?;
                Ok((env.new_global_ref(class)?, env.new_global_ref(context)?))
            })
            .map_err(|error| readable(error.into()))?;
        Ok(Self {
            vm: bridge.vm().clone(),
            class,
            context,
        })
    }
}

fn call<T>(vm: &JavaVM, action: impl FnOnce(&mut Env<'_>) -> jni::errors::Result<T>) -> Result<T> {
    vm.attach_current_thread_for_scope(action)
        .map_err(|error: jni::errors::Error| readable(error.into()))
}

impl Launcher for Widgets {
    fn launch(&self, input: OwnedFd, output: OwnedFd) -> Result<Box<dyn Launched>> {
        let process = call(&self.vm, |env| {
            // Java owns both from here on, whatever it answers.
            let process = env
                .call_static_method(
                    &self.class,
                    jni_str!("start"),
                    jni_sig!("(Landroid/content/Context;II)Ldev/bkpr/android/WidgetProcess;"),
                    &[
                        JValue::Object(self.context.as_ref()),
                        JValue::Int(input.into_raw_fd()),
                        JValue::Int(output.into_raw_fd()),
                    ],
                )?
                .l()?;
            if process.is_null() {
                return Ok(None);
            }
            env.new_global_ref(process).map(Some)
        })?;
        Ok(Box::new(Process {
            vm: self.vm.clone(),
            process: process.context("Android didn't start the widget's process")?,
        }))
    }
}

struct Process {
    vm: JavaVM,
    process: Global<JObject<'static>>,
}

impl Launched for Process {
    fn end(&mut self) {
        let left = call(&self.vm, |env| {
            env.call_method(
                &self.process,
                jni_str!("end"),
                jni_sig!("(J)I"),
                &[JValue::Long(END_MILLIS)],
            )?
            .i()
        });
        match left {
            Ok(DEAD | ABANDONED) => {}
            Ok(_) => eprintln!("Android: a widget's process hasn't ended yet"),
            Err(error) => eprintln!("Android: ending a widget: {error:#}"),
        }
    }
}
