import type { ExtensionAPI, ExtensionContext } from '@oh-my-pi/pi-coding-agent';
import { spawn, type ChildProcess } from 'node:child_process';
import { setTimeout as delayRetry } from 'node:timers/promises';
import { formatInboxWake, modelObservation, observeModels, optionalNativeCallbacks, parseInboxPointer,
  type InboxPointer, type Json } from '../shared/native.ts';
import { registerBkprTools, type OmpBinding, type OmpToolAdapter, type OmpToolSelection } from './tools.ts';
import { createOmpUsageCollector, type OmpUsageCollector } from './usage.ts';

const MAX_FRAME = 1024 * 1024;
const RECEIVER_RETRY_MS = [250, 500, 1000, 2000, 4000] as const;
const BINDING_SOURCE = 'omp_extension';

type Conversation = {
  session: string;
  lifetime: AbortController;
  binding?: OmpBinding;
  retries: number;
  retrying: boolean;
  lastSeenGeneration: number;
};

type Receiver = {
  child: ChildProcess;
  lifetime: AbortController;
  closed: Promise<void>;
};

function object(value: unknown): Json {
  if (!value || typeof value !== 'object' || Array.isArray(value)) throw new Error('expected JSON object');
  return value as Json;
}

function matchesBinding(binding: OmpBinding, revision: unknown, conversation: unknown): boolean {
  if (revision !== binding.generation || !conversation) return false;
  const root = object(conversation);
  return root.id === binding.id && root.source === binding.source && root.generation === binding.generation;
}

async function nativeMcpConflict(cwd: string): Promise<string | undefined> {
  const [{ boundSettings }, { cfgMcpEnableProjectConfig }, { loadAllMCPConfigs, createMCPToolName, validateServerConfig }] =
    await Promise.all([
      import('@oh-my-pi/pi-coding-agent/capability'),
      import('@oh-my-pi/pi-coding-agent/mcp/settings'),
      import('@oh-my-pi/pi-coding-agent/mcp'),
    ]);
  const settings = boundSettings();
  if (!settings) throw new Error('native Omp discovery settings are unavailable');
  // Discover effective configurations, not connected tools: native MCP connections
  // may still be starting when this extension receives session_start.
  const { configs, sources } = await loadAllMCPConfigs(cwd, {
    enableProjectConfig: cfgMcpEnableProjectConfig.get(settings),
  });
  const bkprToolName = createMCPToolName('bkpr', 'whoami');
  for (const [name, config] of Object.entries(configs)) {
    if (createMCPToolName(name, 'whoami') !== bkprToolName || validateServerConfig(name, config).length) continue;
    const alias = name === 'bkpr' ? '' : ` (${JSON.stringify(name)})`;
    const source = sources[name]?.path;
    return `active native Omp MCP registration for bkpr${alias}${source ? ` in ${JSON.stringify(source)}` : ''}; disable or rename it before using the managed Bkpr extension.`;
  }
}

/** Native binding, step-boundary asides and Omp's adapter for the shared Bkpr MCP. */
export default async function bkpr(pi: ExtensionAPI): Promise<void> {
  const activation = await optionalNativeCallbacks('omp');
  if (!activation) return;
  const { native } = activation;
  const { program, environment: launchEnvironment, request, fact, event: captureEvent } = native;
  const lifetime = new AbortController();
  let tools: OmpToolAdapter | undefined;
  let initializingTools: Promise<void> | undefined;
  let conversation: Conversation | undefined;
  let turnOwner: (Conversation & OmpToolSelection) | undefined;
  let bindingRevision = 0;
  let uncertainBinding: { selection: Conversation; binding: OmpBinding } | undefined;
  let warnedSessionId: string | undefined;
  let receiver: Receiver | undefined;
  let disposed = false;
  let promptObserved = false;
  let preflight: Promise<boolean> | undefined;
  let usage: OmpUsageCollector | undefined;
  const publishModel = observeModels(native, () => {
    process.stderr.write('bkpr: Omp native model publication failed\n');
  });
  const observeSelection = (ctx: ExtensionContext): void => {
    if (disposed || ctx.agent.kind !== 'main') return;
    usage ??= createOmpUsageCollector(native, () => {
      ctx.ui.notify('Bkpr native usage publication failed; this collector is inactive.', 'warning');
    });
    usage.observe(ctx);
  };

  const admit = (ctx: ExtensionContext): Promise<boolean> => preflight ??= (async () => {
    let problem: string | undefined;
    try {
      problem = await nativeMcpConflict(ctx.cwd);
    } catch (error) {
      problem = `could not inspect native Omp MCP registrations: ${String(error)}`;
    }
    if (problem && !disposed) ctx.ui.notify(`Bkpr managed integration unavailable: ${problem.slice(0, 512)}`, 'warning');
    return !problem;
  })();

  const current = (selection: Conversation, ctx: ExtensionContext): boolean =>
    conversation === selection && !selection.lifetime.signal.aborted && ctx.sessionManager.getSessionId() === selection.session;

  const stop = (): void => {
    conversation?.lifetime.abort();
    if (receiver && !receiver.lifetime.signal.aborted) {
      receiver.lifetime.abort();
      receiver.child.kill('SIGKILL');
    }
  };

  const notice = async (pointer: InboxPointer, selection: Conversation, id: string, ctx: ExtensionContext, signal: AbortSignal): Promise<void> => {
    if (signal.aborted || !current(selection, ctx)) return;
    const claim = { receiver_id: id, notification_id: pointer.notification_id, generation: pointer.generation };
    const valid = await request({ method: 'wake_validate', ...claim }, signal);
    if (valid.current !== true || signal.aborted || !current(selection, ctx)) return;
    let outcome: Json;
    try {
      pi.sendMessage({
        customType: 'bkpr-message', attribution: 'agent',
        content: formatInboxWake(pointer),
        display: true, details: { id: pointer.notification_id, generation: pointer.generation },
      }, { deliverAs: 'aside', triggerTurn: true });
      // Omp's void API offers no receipt from the asynchronous native queue.
      outcome = { state: 'unknown', reason: 'Omp aside offered; native queue acceptance is unobservable through sendMessage' };
    } catch {
      outcome = { state: 'unknown', reason: 'Omp aside dispatch threw after native acceptance became ambiguous; no replay' };
    }
    await request({ method: 'wake_outcome', ...claim, outcome }, signal);
  };
  const retryReceiver = (selection: Conversation, ctx: ExtensionContext, reason: string): void => {
    if (!current(selection, ctx)) return;
    const delay = RECEIVER_RETRY_MS[selection.retries];
    if (delay === undefined) {
      ctx.ui.notify('Bkpr receiver recovery exhausted; submit a prompt, switch native conversations, or relaunch Bkpr', 'warning');
      return;
    }
    if (selection.retries++ === 0) {
      ctx.ui.notify(`Bkpr receiver stopped (${reason}); reconnecting without replaying native wakes`, 'warning');
    }
    selection.retrying = true;
    void delayRetry(delay, undefined, { signal: selection.lifetime.signal, ref: false }).then(() => {
      selection.retrying = false;
      startReceiver(selection, ctx);
    }, () => {
      selection.retrying = false;
    });
  };

  const startReceiver = (selection: Conversation, ctx: ExtensionContext): void => {
    if (!selection.binding || !current(selection, ctx) || receiver) return;
    let child: ChildProcess;
    try {
      child = spawn(program, ['capture', 'agent-subscribe', selection.session], { env: launchEnvironment, stdio: ['ignore', 'pipe', 'pipe'] });
    } catch {
      retryReceiver(selection, ctx, 'subscriber could not start');
      return;
    }
    const lifetime = new AbortController();
    const { promise: closed, resolve } = Promise.withResolvers<void>();
    receiver = { child, lifetime, closed };
    const { signal } = lifetime;
    let receiverId: string | undefined;
    let delivery = Promise.resolve();
    let pending = Buffer.alloc(0);
    let reason = 'subscriber exited';
    const fail = (failure: string): void => {
      reason = failure;
      lifetime.abort();
      child.kill('SIGKILL');
    };
    child.stderr!.resume(); // Keep pipe drainage independent of user-visible diagnostics.
    child.stdout!.on('data', (chunk: Buffer) => {
      if (signal.aborted) return;
      if (!current(selection, ctx)) { void bind(ctx); return; }
      pending = Buffer.concat([pending, chunk]);
      if (pending.length > MAX_FRAME) { fail('notification frame exceeds limit'); return; }
      let newline: number;
      while ((newline = pending.indexOf(10)) >= 0) {
        const line = pending.subarray(0, newline);
        pending = pending.subarray(newline + 1);
        try {
          const event = object(JSON.parse(line.toString('utf8')));
          if (!receiverId && typeof event.receiver_id === 'string' && event.receiver_id) { receiverId = event.receiver_id; continue; }
          if (!receiverId || !event.notification) throw new Error('notification without receiver handshake');
          const id = receiverId;
          const message = parseInboxPointer(event.notification);
          if (message.session_id !== selection.session || message.generation <= selection.lastSeenGeneration) continue;
          // Native generations increase across receiver registrations, even when the receiver ID is reused.
          selection.lastSeenGeneration = message.generation;
          delivery = delivery.then(() => notice(message, selection, id, ctx, signal)).catch(error => {
            if (!signal.aborted && current(selection, ctx)) ctx.ui.notify(`Bkpr native notification: ${String(error).slice(0, 512)}`, 'warning');
          });
        } catch { fail('notification framing failed'); return; }
      }
    });
    child.on('error', () => {
      if (signal.aborted) return;
      reason = 'subscriber process failed';
      lifetime.abort();
    });
    child.once('exit', () => lifetime.abort());
    child.once('close', () => {
      lifetime.abort();
      receiver = undefined;
      resolve();
      retryReceiver(selection, ctx, reason);
    });
  };

  const confirmBinding = (binding: OmpBinding): void => {
    bindingRevision = binding.generation;
    uncertainBinding = undefined;
  };
  const recoverBinding = async (binding: OmpBinding): Promise<void> => {
    const identity = await request({ method: 'whoami' }, lifetime.signal);
    // An unchanged or unrelated snapshot does not prove that the original write cannot still commit.
    if (!matchesBinding(binding, identity.binding_revision, identity.conversation)) {
      throw new Error('native binding outcome is unconfirmed; no replay');
    }
    confirmBinding(binding);
  };
  const bindActual = async (selection: Conversation, ctx: ExtensionContext): Promise<void> => {
    if (selection.binding || !current(selection, ctx)) return;
    // A killed subscriber still owns the child slot until its pipes close.
    await receiver?.closed;
    if (!current(selection, ctx)) return;
    const { session } = selection;
    const activate = (binding: OmpBinding): void => {
      if (!current(selection, ctx)) return;
      selection.binding = binding;
      warnedSessionId = undefined;
      startReceiver(selection, ctx);
    };
    try {
      if (!session || Buffer.byteLength(session) > 256 || /[\u0000-\u001f\u007f]/u.test(session)) throw new Error('invalid native conversation ID');
      if (uncertainBinding) {
        const pending = uncertainBinding;
        await recoverBinding(pending.binding);
        if (!current(selection, ctx)) return;
        if (pending.selection === selection) { activate(pending.binding); return; }
      }
      for (let attempt = 0; attempt < 2; attempt++) {
        const expected = bindingRevision;
        if (!Number.isSafeInteger(expected + 1)) throw new Error('invalid native conversation binding revision');
        const pending: OmpBinding = { id: session, source: BINDING_SOURCE, generation: expected + 1 };
        uncertainBinding = { selection, binding: pending };
        try {
          // Let this write settle across native switches; only launch shutdown cancels it.
          const reply = await captureEvent({ kind: 'bind', source: BINDING_SOURCE, conversation_id: session,
            expected_revision: expected }, lifetime.signal);
          const snapshot = object(reply.binding);
          const revision = snapshot.revision;
          if (reply.accepted === false && typeof revision === 'number' && Number.isSafeInteger(revision) && revision > expected) {
            uncertainBinding = undefined;
            bindingRevision = revision;
            if (!current(selection, ctx)) return;
            continue;
          }
          if (reply.accepted !== true || !matchesBinding(pending, revision, snapshot.conversation)) {
            throw new Error('invalid native conversation binding receipt');
          }
          confirmBinding(pending);
        } catch {
          if (!current(selection, ctx)) return;
          await recoverBinding(pending);
        }
        activate(pending);
        return;
      }
      throw new Error('native binding changed while selecting the conversation');
    } catch (error) {
      if (!current(selection, ctx) || warnedSessionId === session) return;
      warnedSessionId = session;
      ctx.ui.notify(`Bkpr native conversation: ${String(error).slice(0, 512)}`, 'warning');
    }
  };
  let binding = Promise.resolve();
  const bind = async (ctx: ExtensionContext): Promise<(Conversation & OmpToolSelection) | undefined> => {
    if (ctx.agent.kind !== 'main' || disposed) return;
    if (!await admit(ctx) || disposed) return;
    const session = ctx.sessionManager.getSessionId();
    if (conversation?.session !== session) {
      stop();
      conversation = { session, lifetime: new AbortController(), retrying: false, retries: 0, lastSeenGeneration: 0 };
    }
    const selection = conversation;
    if (!selection.binding) {
      binding = binding.then(() => bindActual(selection, ctx));
      await binding;
    }
    return isBound(selection) && current(selection, ctx) ? selection : undefined;
  };
  const isBound = (selection: Conversation | undefined): selection is Conversation & OmpToolSelection =>
    selection?.binding !== undefined;
  const ensureTools = (ctx: ExtensionContext): Promise<void> | undefined => {
    if (ctx.agent.kind !== 'main' || disposed) return;
    return initializingTools ??= admit(ctx).then(async allowed => {
      if (!allowed || disposed) return;
      tools = await registerBkprTools(pi, native,
        bind, () => isBound(conversation) ? conversation : undefined, lifetime.signal,
      );
    }).catch(error => {
      if (!disposed) ctx.ui.notify(`Bkpr tools unavailable: ${String(error).slice(0, 512)}`, 'warning');
    });
  };
  pi.on('session_start', async (_event, ctx) => {
    observeSelection(ctx);
    await bind(ctx);
    await ensureTools(ctx);
  });
  for (const event of ['session_switch', 'session_branch'] as const) {
    pi.on(event, async (_event, ctx) => {
      if (ctx.agent.kind !== 'main' || disposed) return;
      observeSelection(ctx);
      turnOwner = undefined;
      stop();
      conversation = undefined;
      await bind(ctx);
    });
  }
  pi.on('turn_start', (_event, ctx) => {
    if (disposed || ctx.agent.kind !== 'main' || ctx.mode !== 'tui') return;
    turnOwner = isBound(conversation) && current(conversation, ctx) ? conversation : undefined;
  });
  pi.on('turn_end', async (event, ctx) => {
    if (ctx.agent.kind !== 'main' || disposed) return;
    observeSelection(ctx);
    const owner = turnOwner;
    turnOwner = undefined;
    const message = event.message;
    if (owner && current(owner, ctx) && message?.role === 'assistant' &&
        ['stop', 'length', 'toolUse'].includes(message.stopReason)) {
      // Router aliases are not a serving identity. Known direct APIs can report
      // their concrete model when the response has no separate upstream ID.
      const direct = (message.provider === 'anthropic' && message.api === 'anthropic-messages') ||
        (message.provider === 'openai' && message.api === 'openai-responses') ||
        (message.provider === 'openai-codex' && message.api === 'openai-codex-responses') ||
        (message.provider === 'google' && message.api === 'google-generative-ai');
      const used = message.upstreamModel ?? (direct && message.model !== 'auto' ? message.model : undefined);
      publishModel(owner.binding, modelObservation('last_used', used,
        message.upstreamProvider ?? (direct ? message.provider : undefined)), owner.lifetime.signal);
    }
    await bind(ctx);
  });
  pi.on('after_provider_response', (event, ctx) => {
    if (!disposed && ctx.agent.kind === 'main') {
      observeSelection(ctx);
      usage!.response(event.headers, 'credentialId' in event ? event.credentialId : undefined, ctx);
    }
  });
  pi.on('before_agent_start', async (event, ctx) => {
    if (ctx.agent.kind !== 'main' || disposed) return;
    observeSelection(ctx);
    await ensureTools(ctx);
    if (disposed) return;
    if (event.reason === 'prompt') {
      // Native prompt preparation, not terminal input or semantic OSC status.
      const selection = await bind(ctx);
      if (selection && current(selection, ctx)) {
        // User input can rearm an exhausted subscriber, but automatic turns cannot.
        if (!receiver && !selection.retrying && selection.retries === RECEIVER_RETRY_MS.length) {
          selection.retries = 0;
          startReceiver(selection, ctx);
        }
        if (!promptObserved) {
          try {
            await fact('prompt-submitted', 'omp_extension', selection.session, selection.lifetime.signal);
            if (current(selection, ctx)) promptObserved = true;
          } catch (error) {
            if (current(selection, ctx)) ctx.ui.notify(`Bkpr prompt observation: ${String(error).slice(0, 512)}`, 'warning');
          }
        }
      }
    }
    if (!disposed && tools?.instructions && Array.isArray(event.systemPrompt) && !event.systemPrompt.includes(tools.instructions)) {
      return { systemPrompt: [...event.systemPrompt, tools.instructions] };
    }
  });
  pi.on('session_shutdown', async (_event, ctx) => {
    if (ctx.agent.kind !== 'main') return;
    disposed = true;
    usage?.close();
    lifetime.abort();
    stop();
    await Promise.all([binding, receiver?.closed, (async () => {
      await initializingTools;
      await tools?.close();
    })()]);
  });
}
