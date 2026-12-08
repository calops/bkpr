import { spawn } from 'node:child_process';
import { mkdtemp, mkdir, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { StringDecoder } from 'node:string_decoder';
import { setTimeout as delay } from 'node:timers/promises';

const deadlineMs = 30_000;

class Cdp {
    #id = 0;
    #pending = new Map();
    #events = new Map();
    #error;

    constructor(read, write) {
        this.write = write;
        const decoder = new StringDecoder('utf8');
        let pending = '';
        read.on('data', chunk => {
            pending += decoder.write(chunk);
            let end;
            while ((end = pending.indexOf('\0')) !== -1) {
                const packet = pending.slice(0, end);
                pending = pending.slice(end + 1);
                if (packet) this.#receive(JSON.parse(packet));
            }
        });
        read.on('end', () => this.fail(new Error('Chrome closed its CDP pipe')));
        read.on('error', error => this.fail(error));
        write.on('error', error => this.fail(error));
    }

    #receive(message) {
        if (message.id !== undefined) {
            this.#pending.get(message.id)?.(message.error && new Error(message.error.message), message.result);
            return;
        }
        this.#events.get(message.method)?.(null, message.params);
    }

    fail(error) {
        this.#error ??= error;
        for (const complete of this.#pending.values()) complete(error);
        for (const complete of this.#events.values()) complete(error);
    }

    #wait(registry, key, label) {
        if (this.#error) return Promise.reject(this.#error);
        if (registry.has(key)) throw new Error(`Already waiting on CDP ${label}`);
        return new Promise((resolve, reject) => {
            const timer = setTimeout(() => complete(new Error(`Timed out waiting for CDP ${label}`)), deadlineMs);
            const complete = (error, value) => {
                clearTimeout(timer);
                registry.delete(key);
                if (error) reject(error);
                else resolve(value);
            };
            registry.set(key, complete);
        });
    }

    async send(method, params = {}, sessionId) {
        const id = ++this.#id;
        const response = this.#wait(this.#pending, id, method);
        if (!this.#error) this.write.write(`${JSON.stringify({ id, method, params, sessionId })}\0`);
        return response;
    }

    event(method) {
        return this.#wait(this.#events, method, method);
    }

    async page(contextId) {
        const { targetId } = await this.send('Target.createTarget', {
            url: 'about:blank', browserContextId: contextId,
        });
        const { sessionId } = await this.send('Target.attachToTarget', { targetId, flatten: true });
        return (method, params) => this.send(method, params, sessionId);
    }
}

export async function withChrome(executable, signal, run) {
    const root = await mkdtemp(join(tmpdir(), 'bkpr-replay-'));
    try {
        const env = {};
        for (const key of ['PATH', 'LANG', 'LC_ALL', 'LD_LIBRARY_PATH', 'FONTCONFIG_FILE', 'FONTCONFIG_PATH']) {
            if (process.env[key] !== undefined) env[key] = process.env[key];
        }
        for (const [key, name] of Object.entries({
            HOME: 'home', XDG_CONFIG_HOME: 'config', XDG_CACHE_HOME: 'cache',
            XDG_DATA_HOME: 'data', XDG_STATE_HOME: 'state', XDG_RUNTIME_DIR: 'run',
        })) {
            env[key] = join(root, name);
            await mkdir(env[key], { mode: 0o700 });
        }
        signal.throwIfAborted();
        const child = spawn(executable, [
            '--headless', '--remote-debugging-pipe', `--user-data-dir=${join(root, 'profile')}`,
            '--no-first-run', '--no-default-browser-check', '--disable-background-networking',
            '--disable-component-update', '--disable-sync', '--disable-breakpad',
            '--disable-crash-reporter', '--password-store=basic', '--no-proxy-server',
            '--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1, EXCLUDE [::1]',
            '--disable-background-timer-throttling', '--disable-renderer-backgrounding',
            '--disable-backgrounding-occluded-windows', 'about:blank',
        ], { env, detached: true, stdio: ['ignore', 'ignore', 'pipe', 'pipe', 'pipe'] });
        const cdp = new Cdp(child.stdio[4], child.stdio[3]);
        let stderr = '';
        child.stderr.setEncoding('utf8');
        child.stderr.on('data', chunk => { stderr = (stderr + chunk).slice(-4096); });
        const exited = new Promise(resolve => {
            child.once('error', error => cdp.fail(error));
            child.once('close', resolve);
        });
        const interrupt = () => cdp.fail(signal.reason);
        const close = async () => {
            if (child.exitCode !== null || child.signalCode !== null || !child.pid) return;
            child.stdio[3].end();
            for (const termination of ['SIGTERM', 'SIGKILL']) {
                if (await Promise.race([exited.then(() => true), delay(1000, false, { ref: false })])) return;
                try { process.kill(-child.pid, termination); }
                catch (error) { if (error.code !== 'ESRCH') throw error; }
            }
            await exited;
        };
        signal.addEventListener('abort', interrupt, { once: true });
        try {
            signal.throwIfAborted();
            return await run(cdp);
        } catch (error) {
            if (stderr) error.message += `\nPrivate Chrome stderr (tail):\n${stderr.trimEnd()}`;
            throw error;
        } finally {
            signal.removeEventListener('abort', interrupt);
            // Browser.close can close the pipe before its reply arrives.
            if (!signal.aborted) await cdp.send('Browser.close').catch(() => {});
            await close();
        }
    } finally {
        await rm(root, { force: true, recursive: true });
    }
}

export async function evaluate(page, source) {
    const reply = await page('Runtime.evaluate', {
        expression: `${source}\n//# sourceURL=bkpr-replay-verifier.js`,
        awaitPromise: true, returnByValue: true,
    });
    if (reply.exceptionDetails) {
        throw new Error(reply.exceptionDetails.exception?.description ?? reply.exceptionDetails.text);
    }
    return reply.result.value;
}

export async function trace(cdp, action) {
    await cdp.send('Tracing.start', {
        transferMode: 'ReturnAsStream',
        traceConfig: { includedCategories: ['devtools.timeline', 'blink.user_timing'] },
    });
    let completed;
    const result = await action().finally(async () => {
        // Register before sending Tracing.end; the completion event may arrive first.
        [completed] = await Promise.all([cdp.event('Tracing.tracingComplete'), cdp.send('Tracing.end')]);
    });
    const { dataLossOccurred, stream } = completed;
    if (dataLossOccurred || !stream) throw new Error('Chrome did not return a complete trace');
    let text = '';
    const decoder = new StringDecoder('utf8');
    try {
        for (;;) {
            const part = await cdp.send('IO.read', { handle: stream, size: 1024 * 1024 });
            text += part.base64Encoded ? decoder.write(Buffer.from(part.data, 'base64')) : part.data;
            if (part.eof) break;
        }
    } finally {
        await cdp.send('IO.close', { handle: stream });
    }
    return { result, text: text + decoder.end() };
}
