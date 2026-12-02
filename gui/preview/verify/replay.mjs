import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { mkdir, mkdtemp, writeFile } from 'node:fs/promises';
import { arch, platform, release } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { performance } from 'node:perf_hooks';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';
import { evaluate, trace, withChrome } from './cdp.mjs';

const widths = [320, 393, 480];
const modes = ['incremental', 'reference'];
const fixtureEdges = ['sparse edit', 'scroll', 'dense redraw', 'image move', 'image replacement', 'image removal'];
const nextFrame = 'new Promise(resolve => requestAnimationFrame(() => resolve(performance.now())))';
const doubleFrame = `await (${nextFrame}); await (${nextFrame});`;

function cli() {
    const { values } = parseArgs({ options: {
        url: { type: 'string', default: 'http://127.0.0.1:8417/' },
        chrome: { type: 'string', default: 'google-chrome' },
        imagemagick: { type: 'string', default: 'magick' },
        output: { type: 'string' },
        iterations: { type: 'string', default: '20' },
        build: { type: 'string', default: 'unspecified' },
        help: { type: 'boolean', short: 'h' },
    } });
    if (values.help) {
        console.log(`Usage: node gui/preview/verify/replay.mjs [options]

Start the browser preview separately (nix develop .#mobile -c mobile-preview).
Uses an isolated headless Chrome with CDP over pipes and ImageMagick PNG decoding.

  --url URL            Loopback preview URL (default http://127.0.0.1:8417/)
  --chrome PATH        Chrome/Chromium executable (default google-chrome)
  --imagemagick PATH   ImageMagick executable (default magick)
  --output DIR         New evidence directory (default target/smoke/mobile-replay-*)
  --iterations N       Measured repetitions per edge, mode and width (default 20, min 2)
  --build LABEL        Preview build mode/revision to record in evidence

Compares every recording index at 320, 393, and 480 CSS px. Benchmarks the
forward 0→1 sparse edit and 2→3 dense redraw in separate runs, without
screenshots. Outputs exact grid captures, Chrome traces, and report.json.`);
        return;
    }
    const url = new URL(values.url);
    assert(['http:', 'https:'].includes(url.protocol) && ['127.0.0.1', '[::1]'].includes(url.hostname)
        && !url.username && !url.password, '--url must be a loopback HTTP(S) URL without credentials');
    const iterations = Number(values.iterations);
    assert(Number.isSafeInteger(iterations) && iterations >= 2 && iterations <= 100,
        '--iterations must be an integer from 2 to 100');
    return { ...values, url, iterations };
}

async function openPreview(page, viewport, url, mode, signal) {
    await page('Emulation.setDeviceMetricsOverride', {
        ...viewport, deviceScaleFactor: 1, mobile: true,
    });
    await page('Page.bringToFront');
    const preview = new URL(url);
    preview.searchParams.set('replay', '1');
    if (mode === 'reference') preview.searchParams.set('reference', '1');
    else preview.searchParams.delete('reference');
    const { errorText } = await page('Page.navigate', { url: preview.href });
    assert(!errorText, `${preview.href}: ${errorText}`);
    const deadline = performance.now() + 25_000;
    let lastIndex;
    while (performance.now() < deadline) {
        const state = await evaluate(page, `(() => {
            const replay = window.bkprReplay;
            return {
                href: location.href,
                lastIndex: replay?.lastIndex(),
                index: replay?.stats()?.index,
                columns: replay?.stats()?.columns,
            };
        })()`);
        if (state.href === preview.href && state.index === 0 && state.columns > 0) {
            lastIndex = state.lastIndex;
            break;
        }
        await delay(50, undefined, { signal });
    }
    assert(Number.isSafeInteger(lastIndex) && lastIndex >= fixtureEdges.length,
        `${preview.href}: replay bridge was not ready at index 0 with at least ${fixtureEdges.length} events`);
    // Auto-open includes Slint's 220 ms route animation. Budget that animation
    // only at startup; normal transitions use frame opportunities, not a sleep.
    const actual = await evaluate(page, `(async () => {
        await document.fonts.ready;
        const until = performance.now() + 250;
        while (await (${nextFrame}) < until) {}
        ${doubleFrame}
        return { width: innerWidth, height: innerHeight, dpr: devicePixelRatio };
    })()`);
    assert.deepEqual(actual, { ...viewport, dpr: 1 }, `${mode}: unexpected viewport`);
    return lastIndex;
}

async function withPreviews(cdp, viewport, options, modes, signal, run) {
    const contexts = [];
    const pages = {};
    let lastIndex;
    try {
        for (const mode of modes) {
            const { browserContextId } = await cdp.send('Target.createBrowserContext');
            contexts.push(browserContextId);
            const page = await cdp.page(browserContextId);
            const last = await openPreview(page, viewport, options.url, mode, signal);
            assert(lastIndex === undefined || lastIndex === last, 'Replay instances disagree on lastIndex()');
            lastIndex = last;
            pages[mode] = page;
        }
        return await run(pages, lastIndex);
    } finally {
        await Promise.all(contexts.map(id => cdp.send('Target.disposeBrowserContext', { browserContextId: id })));
    }
}

function validateStats(stats, index) {
    assert.equal(stats?.index, index, 'Replay did not reach the requested index');
    for (const key of ['columns', 'rows', 'cell_width', 'cell_height']) {
        assert(Number.isSafeInteger(stats[key]) && stats[key] > 0, `Invalid replay stats.${key}`);
    }
    for (const key of ['decode_ms', 'project_ms', 'top_inset']) {
        assert(Number.isFinite(stats[key]) && stats[key] >= 0, `Invalid replay stats.${key}`);
    }
    for (const key of ['invalidated_rows', 'uploaded_textures']) {
        assert(Number.isSafeInteger(stats[key]) && stats[key] >= 0, `Invalid replay stats.${key}`);
    }
    return stats;
}

function gridClip(stats, { width, height }) {
    const { top_inset: top, columns, rows, cell_width: cellWidth, cell_height: cellHeight } = stats;
    const y = Math.floor(top);
    const bottom = Math.min(height, Math.ceil(top + width * rows * cellHeight / (columns * cellWidth)));
    assert(bottom > y, 'Terminal grid has no visible pixels');
    return { x: 0, y, width, height: bottom - y, scale: 1 };
}

function decodePixels(executable, png, clip, signal) {
    assert.equal(png.readUInt32BE(16), clip.width, 'CDP PNG width differs from crop width');
    assert.equal(png.readUInt32BE(20), clip.height, 'CDP PNG height differs from crop height');
    const bytes = clip.width * clip.height * 4;
    return new Promise((resolve, reject) => {
        const child = execFile(executable, ['png:-', '-alpha', 'on', '-depth', '8', 'rgba:-'], {
            encoding: 'buffer', maxBuffer: bytes + 4096, timeout: 15_000, signal,
        }, (error, pixels) => {
            if (error) reject(error);
            else if (pixels.length !== bytes) reject(new Error(`Decoded ${pixels.length} pixel bytes, expected ${bytes}`));
            else resolve(pixels);
        });
        child.stdin.on('error', () => {}); // execFile reports child failure; a closed stdin may additionally emit EPIPE.
        child.stdin.end(png);
    });
}

async function capture(page, index, viewport, options, path, signal) {
    await page('Page.bringToFront');
    const stats = validateStats(await evaluate(page, `(async () => {
        if (document.visibilityState !== 'visible') throw new Error('Replay target is not visible');
        bkprReplay.show(${index});
        ${doubleFrame}
        return bkprReplay.stats();
    })()`), index);
    const clip = gridClip(stats, viewport);
    const started = performance.now();
    const reply = await page('Page.captureScreenshot', { format: 'png', fromSurface: true, clip });
    const screenshotMs = performance.now() - started;
    const png = Buffer.from(reply.data, 'base64');
    await writeFile(path, png);
    const pixels = await decodePixels(options.imagemagick, png, clip, signal);
    return { stats, clip, screenshotMs, pixels };
}

function differentPixels(left, right, { width }) {
    let count = 0;
    let x1 = width, y1 = Infinity, x2 = -1, y2 = -1;
    for (let offset = 0; offset < left.length; offset += 4) {
        if (left.readUInt32LE(offset) === right.readUInt32LE(offset)) continue;
        count++;
        const x = (offset / 4) % width;
        const y = Math.floor(offset / (width * 4));
        x1 = Math.min(x1, x); x2 = Math.max(x2, x);
        y1 = Math.min(y1, y); y2 = Math.max(y2, y);
    }
    return { count, bounds: count ? { x: x1, y: y1, width: x2 - x1 + 1, height: y2 - y1 + 1 } : null };
}

function uniform(pixels) {
    const first = pixels.readUInt32LE(0);
    for (let offset = 4; offset < pixels.length; offset += 4) {
        if (pixels.readUInt32LE(offset) !== first) return false;
    }
    return true;
}

async function checkPixels(cdp, viewport, options, dir, signal, frames) {
    await withPreviews(cdp, viewport, options, modes, signal, async (pages, lastIndex) => {
        let previous;
        for (let index = 0; index <= lastIndex; index++) {
            const label = index ? fixtureEdges[index - 1] ?? `index ${index}` : 'initial';
            const snapshots = {};
            for (const mode of modes) {
                const png = `${mode}-${index}.png`;
                snapshots[mode] = { png, ...await capture(pages[mode], index, viewport, options, join(dir, png), signal) };
            }
            const { incremental, reference } = snapshots;
            const sameGeometry = Object.keys(reference.clip).every(key => incremental.clip[key] === reference.clip[key]);
            const diff = sameGeometry ? differentPixels(incremental.pixels, reference.pixels, reference.clip) : null;
            const changedFromPrevious = previous?.equals(reference.pixels) === false;
            const errors = [];
            if (!diff) errors.push('unequal grid geometry');
            else if (diff.count) errors.push(`${diff.count} different grid pixels (${JSON.stringify(diff.bounds)})`);
            if (index === 0 && uniform(reference.pixels)) errors.push('initial reference grid is a single color');
            if (index > 0 && index <= fixtureEdges.length && !changedFromPrevious) {
                errors.push('reference grid did not visibly change');
            }
            const evidence = { index, label, diff, changedFromPrevious, errors };
            for (const [mode, { clip, png, stats, screenshotMs }] of Object.entries(snapshots)) {
                evidence[mode] = { clip, png, stats, screenshotMs };
            }
            frames.push(evidence);
            previous = reference.pixels;
        }
    });
}

async function sample(page, edge, mark) {
    const observation = await evaluate(page, `(async () => {
        bkprReplay.show(${edge.index - 1});
        ${doubleFrame}
        if (bkprReplay.stats().index !== ${edge.index - 1}) throw new Error('Replay did not reach benchmark predecessor');
        const prefix = ${JSON.stringify(mark)};
        performance.mark(prefix + ':start');
        const start = performance.now();
        bkprReplay.show(${edge.index});
        const applied = performance.now();
        performance.mark(prefix + ':applied');
        const nextFrameAt = await (${nextFrame});
        const observedAt = await (${nextFrame});
        performance.mark(prefix + ':observed');
        return {
            stats: bkprReplay.stats(), showMs: applied - start,
            firstObserverRafMs: nextFrameAt - start, secondObserverRafMs: observedAt - start,
        };
    })()`);
    return { ...observation, stats: validateStats(observation.stats, edge.index) };
}

function callbackObserver(events, mark) {
    const phase = suffix => events.find(event => event.name === `${mark}:${suffix}` && event.cat === 'blink.user_timing');
    const start = phase('start');
    const applied = phase('applied');
    const observed = phase('observed');
    assert(start && applied && observed, `${mark}: trace is missing replay marks`);
    const within = event => event.pid === start.pid && event.tid === start.tid
        && event.ts >= start.ts && event.ts <= observed.ts;
    const onThread = events.filter(within);
    // A replay update invalidates Slint and requests a Winit animation frame.
    // Follow the request IDs from show(), excluding our later observer callbacks.
    const requested = new Set(onThread.filter(event => event.name === 'RequestAnimationFrame' && event.ts <= applied.ts)
        .map(event => event.args?.data?.id).filter(id => id !== undefined));
    const redraws = onThread.filter(event => event.name === 'FireAnimationFrame' && event.ph === 'X'
        && requested.has(event.args?.data?.id) && event.ts >= applied.ts && event.dur > 0);
    assert(redraws.length > 0, `${mark}: no completed renderer animation-frame callback traced from show()`);
    return {
        rendererCallbacks: redraws.length,
        rendererCallbackMs: redraws.reduce((sum, event) => sum + event.dur, 0) / 1000,
        showToRendererCallbackEndMs: (Math.max(...redraws.map(event => event.ts + event.dur)) - start.ts) / 1000,
    };
}

function summarize(samples) {
    const stat = key => sample => sample.stats[key];
    const extractors = {
        decodeMs: stat('decode_ms'), projectMs: stat('project_ms'), invalidatedRows: stat('invalidated_rows'),
        uploadedTextures: stat('uploaded_textures'), showMs: sample => sample.showMs,
        rendererCallbackMs: sample => sample.rendererCallbackMs,
        showToRendererCallbackEndMs: sample => sample.showToRendererCallbackEndMs,
        firstObserverRafMs: sample => sample.firstObserverRafMs, secondObserverRafMs: sample => sample.secondObserverRafMs,
    };
    return Object.fromEntries(Object.entries(extractors).map(([key, get]) => {
        const sorted = samples.map(get).sort((a, b) => a - b);
        const percentile = fraction => sorted[Math.ceil(sorted.length * fraction) - 1];
        return [key, { min: sorted[0], p50: percentile(0.5), p95: percentile(0.95), max: sorted.at(-1) }];
    }));
}

async function benchmark(cdp, viewport, options, dir, signal, output) {
    const edges = [{ name: 'sparse', index: 1 }, { name: 'dense', index: 3 }];
    for (const mode of modes) {
        await withPreviews(cdp, viewport, options, [mode], signal, async pages => {
            const page = pages[mode];
            for (let n = 0; n < 3; n++) {
                for (const edge of edges) await sample(page, edge, `warmup-${edge.name}-${n}`);
            }
            const { result, text } = await trace(cdp, async () => {
                const rounds = [];
                for (let n = 0; n < options.iterations; n++) {
                    const order = n % 2 === 0 ? edges : [...edges].reverse();
                    for (const edge of order) {
                        const mark = `replay-${edge.name}-${n}`;
                        rounds.push({ workload: edge.name, index: edge.index, iteration: n, mark,
                            ...await sample(page, edge, mark) });
                    }
                }
                return rounds;
            });
            const traceFile = `${mode}-trace.json`;
            await writeFile(join(dir, traceFile), text);
            const { traceEvents } = JSON.parse(text);
            const samples = result.map(({ mark, ...sample }) => ({ mark, ...sample, ...callbackObserver(traceEvents, mark) }));
            const groups = {};
            for (const { name } of edges) {
                const group = samples.filter(sample => sample.workload === name);
                groups[name] = { summary: summarize(group), samples: group };
            }
            output[mode] = { traceFile, workloads: groups };
            if (mode === 'incremental') {
                for (let n = 0; n < options.iterations; n++) {
                    const sparse = groups.sparse.samples[n].stats.invalidated_rows;
                    const dense = groups.dense.samples[n].stats.invalidated_rows;
                    assert(sparse > 0 && dense > sparse,
                        `${viewport.width}px iteration ${n}: sparse and dense invalidated ${sparse} and ${dense} rows`);
                }
            }
        });
    }
}

async function main(options, signal) {
    const base = options.output ? dirname(resolve(options.output)) : fileURLToPath(new URL('../../../target/smoke/', import.meta.url));
    await mkdir(base, { recursive: true });
    const output = options.output ? resolve(options.output) : await mkdtemp(join(base, 'mobile-replay-'));
    if (options.output) await mkdir(output);
    console.log(`Writing browser evidence to ${output}`);
    const report = {
        passed: false, url: options.url.href, build: options.build, iterations: options.iterations,
        observedAt: new Date().toISOString(), environment: { node: process.version, os: platform(), release: release(), arch: arch() },
        viewportResults: [],
        measurements: {
            screenshots: 'CDP capture round trip (capture, PNG encoding and transfer); not included in any benchmark sample',
            rendererCallbackMs: 'Main-thread wall duration of Chrome timeline animation callbacks requested inside show(); includes Winit/Slint drawing and WebGL submission, not GPU completion',
            showToRendererCallbackEndMs: 'Trace time from show() start to the end of its renderer callback; includes frame scheduling delay',
            observerRafMs: 'Browser frame opportunities only; not a physical presentation timestamp',
        },
        notCovered: [
            'Independent reference snapshots exercise state application, not an independent Slint renderer or an upstream terminal pixel oracle.',
            'This loopback headless Chrome run does not cover Android, physical presentation, device refresh rate, GPU completion or high-DPR output.',
            'Recorded forward replay and warm adjacent-edge timings do not cover live PTY input, resizing during replay, dropped/reordered updates, sustained loads or timing cold startup.',
        ],
    };
    try {
        await withChrome(options.chrome, signal, async cdp => {
            report.environment.chrome = await cdp.send('Browser.getVersion');
            for (const width of widths) {
                const viewport = { width, height: Math.round(width * 20 / 9) };
                const dir = join(output, `${width}`);
                await mkdir(dir);
                const result = { ...viewport, frames: [], benchmark: {} };
                report.viewportResults.push(result);
                await checkPixels(cdp, viewport, options, dir, signal, result.frames);
                if (result.frames.every(frame => frame.errors.length === 0)) {
                    console.log(`${width}px: ${result.frames.length} grid frames match exactly`);
                }
            }
            const failures = report.viewportResults.flatMap(({ width, frames }) => frames.flatMap(({ index, label, errors }) =>
                errors.map(error => `${width}px index ${index} (${label}): ${error}`)));
            assert(failures.length === 0, `Replay pixel verification failed:\n${failures.join('\n')}`);
            for (const result of report.viewportResults) {
                const { width, height } = result;
                await benchmark(cdp, { width, height }, options, join(output, `${width}`), signal, result.benchmark);
                for (const [mode, { workloads }] of Object.entries(result.benchmark)) {
                    const sparse = workloads.sparse.summary.rendererCallbackMs;
                    const dense = workloads.dense.summary.rendererCallbackMs;
                    console.log(`${width}px ${mode} callback p50/p95: sparse ${sparse.p50.toFixed(2)}/${sparse.p95.toFixed(2)} ms, dense ${dense.p50.toFixed(2)}/${dense.p95.toFixed(2)} ms`);
                }
            }
        });
        report.passed = true;
    } catch (error) {
        report.error = error.message;
        throw error;
    } finally {
        await writeFile(join(output, 'report.json'), `${JSON.stringify(report, null, 2)}\n`);
    }
}

try {
    const options = cli();
    if (options) {
        const controller = new AbortController();
        for (const signal of ['SIGINT', 'SIGTERM']) {
            process.once(signal, () => controller.abort(new Error(`Interrupted by ${signal}`)));
        }
        await main(options, controller.signal);
    }
} catch (error) {
    console.error(error instanceof Error ? error.message : error);
    process.exitCode = 1;
}
