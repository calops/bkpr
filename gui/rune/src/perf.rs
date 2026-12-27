//! Headless frame-cost measurement of the glass material.
//!
//! Renders the demo scenes on the GPU at phone size and 3× scale with the production glass
//! (backdrop blur, tint and drop shadow) at its default and lightest blur, and with opaque faces (which keep the shadow),
//! while scrolling the content under the floating glass every frame so the blur's backdrop always
//! changes. Reports cold first-frame time and steady-state CPU and GPU frame times per
//! configuration.

use crate::app::{AppState, PHONE, demo_app};
use anyhow::{Result, anyhow};
use rune::tooling::headless::{HeadlessStepper, HeadlessStepperConfig};
use serde_json::{Value, json};
use std::time::Instant;

/// Scenes measured, with the scroll viewport moved under the glass each frame.
const CASES: &[(&str, &str)] = &[
    ("home", "home"),
    ("workspaces", "workspaces"),
    ("chat", "transcript"),
    ("pane", "terminal-well"),
];
const WARMUP: usize = 30;
const FRAMES: usize = 240;
const SCALE: f32 = 3.0;

fn percentile(values: &mut [f64], fraction: f64) -> f64 {
    if values.is_empty() {
        return f64::NAN;
    }
    values.sort_by(f64::total_cmp);
    let index = ((values.len() - 1) as f64 * fraction).round() as usize;
    values[index]
}

fn summary(mut values: Vec<f64>) -> Value {
    let mean = values.iter().sum::<f64>() / values.len().max(1) as f64;
    json!({
        "mean": mean,
        "p50": percentile(&mut values, 0.50),
        "p95": percentile(&mut values, 0.95),
        "p99": percentile(&mut values, 0.99),
        "max": percentile(&mut values, 1.0),
    })
}

/// Glass configurations measured: the default 8-point blur, the lightest 1-point blur and solid.
const BLURS: &[Option<f32>] = &[Some(8.0), Some(1.0), None];

fn case(scene: &str, scroller: &str, blur: Option<f32>) -> Result<Value> {
    let cold = Instant::now();
    let mut stepper: HeadlessStepper<AppState> = demo_app()
        .headless_stepper(HeadlessStepperConfig {
            size: Some(PHONE),
            scale: SCALE,
            dark: true,
            scene: Some(scene.into()),
            gpu_timestamps: true,
            ..HeadlessStepperConfig::default()
        })
        .map_err(|error| anyhow!(error))?;
    stepper.update(move |state, _| {
        state.model.appearance.glass = blur.is_some();
        if let Some(blur) = blur {
            state.model.appearance.blur = blur;
        }
    });
    let first = stepper.step_frame().map_err(|error| anyhow!(error))?;
    let cold_ms = cold.elapsed().as_secs_f64() * 1000.0;
    stepper
        .step_frames(WARMUP)
        .map_err(|error| anyhow!(error))?;
    let (mut cpu, mut gpu) = (Vec::new(), Vec::new());
    let (mut passes, mut layer_bytes) = (0, 0);
    for frame in 0..FRAMES {
        let phase = (frame as f32 / FRAMES as f32) * std::f32::consts::TAU;
        let y = 200.0 * (1.0 - phase.cos());
        let key = scroller.to_owned();
        stepper.update(move |_, tx| tx.scroll_to_instant(key, 0.0, y));
        let timings = stepper.step_frame().map_err(|error| anyhow!(error))?;
        cpu.push(timings.total_cpu_ms());
        if let Some(ms) = timings.gpu_ms {
            gpu.push(ms);
        }
        passes = passes.max(timings.extra_passes);
        layer_bytes = layer_bytes.max(timings.layer_bytes);
    }
    Ok(json!({
        "scene": scene,
        "glass": blur.is_some(),
        "blur": blur,
        "cold_first_frame_ms": cold_ms,
        "first_frame_cpu_ms": first.total_cpu_ms(),
        "first_frame_gpu_ms": first.gpu_ms,
        "instances": first.instance_count,
        "frames": FRAMES,
        "cpu_ms": summary(cpu),
        "gpu_ms": if gpu.is_empty() { Value::Null } else { summary(gpu) },
        "max_extra_passes": passes,
        "max_layer_bytes": layer_bytes,
    }))
}

/// Measure every case with glass at each blur radius and without glass effects.
pub fn measure() -> Result<Value> {
    let mut results = Vec::new();
    for (scene, scroller) in CASES {
        for blur in BLURS {
            results.push(case(scene, scroller, *blur)?);
        }
    }
    Ok(json!({
        "viewport": {"points": [PHONE.0, PHONE.1], "scale": SCALE},
        "warmup_frames": WARMUP,
        "cases": results,
    }))
}
