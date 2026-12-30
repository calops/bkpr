import { expect, mock, test } from 'bun:test';
import type { ExtensionAPI, ExtensionContext } from '@earendil-works/pi-coding-agent';
import { EventEmitter } from 'node:events';
import { PassThrough } from 'node:stream';
import { setImmediate as nextTurn } from 'node:timers/promises';
import type { Json, NativeCallbacks } from '../shared/native.ts';

type Child = EventEmitter & { stdout: PassThrough; stderr: PassThrough; killed: boolean; kill(): boolean };
const children: { args: string[]; child: Child }[] = [];
// Run separately from the other native adapters: only the subscription process boundary is replaced.
mock.module('node:child_process', () => ({
  spawn(_program: string, args: string[]) {
    const child: Child = Object.assign(new EventEmitter(), {
      stdout: new PassThrough(), stderr: new PassThrough(), killed: false,
      kill() { this.killed = true; queueMicrotask(() => child.emit('close', 0)); return true; },
    });
    children.push({ args, child });
    return child;
  },
}));
// Import after installing the process boundary: a static import would bind the real spawn first.
const { registerPiCapture } = await import('./index');

function fixture(name: string, launchId = name) {
  const facts: { command: string; source: string; session: string }[] = [];
  const requests: Json[] = [];
  const messages: Json[] = [];
  const usage: Json[] = [];
  const models: Json[] = [];
  const warnings: string[] = [];
  const handlers = new Map<string, (event: Json, ctx: ExtensionContext) => Promise<void> | void>();
  let session = 'native-root-a';
  let bind: (() => Promise<void>) | undefined;
  let validate: (() => Promise<Json>) | undefined;
  let failOutcome = false;
  let throwDispatch = false;
  const native: NativeCallbacks = {
    program: '/private/bkpr', environment: { BKPR_CAPTURE_LAUNCH_ID: launchId },
    async fact(command, source, session) {
      facts.push({ command, source, session });
    },
    async usage(value) { usage.push(structuredClone(value)); return { accepted: true }; },
    async event(value) {
      if (value.kind === 'model') {
        models.push(structuredClone(value));
        return { accepted: true };
      }
      if (value.kind !== 'bind') throw new Error('unexpected Pi capture event');
      facts.push({ command: 'bind', source: String(value.source), session: String(value.conversation_id) });
      await bind?.();
      const revision = Number(value.expected_revision ?? 0) + 1;
      return { accepted: true, binding: { revision, conversation: {
        id: value.conversation_id, source: value.source, generation: revision,
      } } };
    },
    async request(value, signal) {
      requests.push(value);
      if (signal?.aborted) throw new Error('cancelled');
      if (value.method === 'wake_validate') return validate ? await validate() : { current: true };
      if (failOutcome) throw new Error('outcome unknown');
      return {};
    },
  };
  const api = {
    on(name: string, handler: (event: Json, ctx: ExtensionContext) => Promise<void> | void) { handlers.set(name, handler); },
    registerMcpServer() {},
    sendMessage(message: Json, options: Json) {
      messages.push({ message, options });
      if (throwDispatch) throw new Error('native dispatch may already have happened');
    },
  } as unknown as ExtensionAPI;
  const ctx = { mode: 'tui', sessionManager: { getSessionId: () => session },
    ui: { notify(message: string) { warnings.push(message); } } } as unknown as ExtensionContext;
  registerPiCapture(api, native, `/private/${name}/capture.json`);
  const emit = async (event: string, value: Json = {}) => { await handlers.get(event)?.(value, ctx); };
  const receiver = () => children.at(-1)!.child;
  const handshake = () => receiver().stdout.write('{"receiver_id":"native-receiver"}\n');
  const notify = (id: string, overrides: Json = {}) => receiver().stdout.write(JSON.stringify({ notification: {
    notification_id: id, generation: 1, session_id: session,
    channel_wake: { batch_id: id, channel_id: 'channel', pending_count: 1 },
    body: 'PRIVATE_PEER_BODY', ...overrides,
  } }) + '\n');
  return { facts, requests, messages, usage, models, warnings, emit, receiver, handshake, notify,
    setSession(value: string) { session = value; },
    setProvider(value: string) { Object.assign(ctx, { model: { provider: value } }); },
    setBind(value: () => Promise<void>) { bind = value; },
    setValidate(value: () => Promise<Json>) { validate = value; },
    failOutcome() { failOutcome = true; },
    throwDispatch() { throwDispatch = true; },
  };
}

async function settle(): Promise<void> {
  await nextTurn();
  await nextTurn();
}

test('startup awaits exact binding and first submitted prompt is launch-wide across native replacement', async () => {
  const first = fixture('lifecycle');
  const gate = Promise.withResolvers<void>();
  first.setBind(() => gate.promise);
  const before = children.length;
  let started = false;
  const startup = first.emit('session_start', { reason: 'startup' }).then(() => { started = true; });
  await settle();
  expect(started).toBe(false);
  expect(children).toHaveLength(before);
  expect(first.facts).toEqual([{ command: 'bind', source: 'pi_extension', session: 'native-root-a' }]);
  gate.resolve();
  await startup;
  expect(children).toHaveLength(before + 1);
  await first.emit('before_agent_start', { messageType: 'custom', message: { content: 'not a user prompt' } });
  expect(first.facts).toHaveLength(1);
  await first.emit('before_agent_start', { messageType: 'user', prompt: 'PRIVATE_PROMPT' });
  await first.emit('before_agent_start', { messageType: 'user', prompt: 'SECOND_PRIVATE_PROMPT' });
  expect(first.facts).toEqual([
    { command: 'bind', source: 'pi_extension', session: 'native-root-a' },
    { command: 'prompt-submitted', source: 'pi_extension', session: 'native-root-a' },
  ]);
  const oldReceiver = first.receiver();
  await first.emit('session_shutdown', { reason: 'resume' });
  expect(oldReceiver.killed).toBe(true);
  const resumed = fixture('lifecycle');
  resumed.setSession('native-root-b');
  await resumed.emit('session_start', { reason: 'resume' });
  await resumed.emit('before_agent_start', { messageType: 'user', prompt: 'PRIVATE_RESUMED_PROMPT' });
  expect(resumed.facts).toEqual([{ command: 'bind', source: 'pi_extension', session: 'native-root-b' }]);
  await resumed.emit('session_shutdown', { reason: 'quit' });
  const fresh = fixture('lifecycle', 'new-launch');
  await fresh.emit('session_start');
  await fresh.emit('before_agent_start', { messageType: 'user' });
  expect(fresh.facts.filter(fact => fact.command === 'prompt-submitted')).toHaveLength(1);
  await fresh.emit('session_shutdown');
});

test('ambiguous bind never redispatches through a replacement runtime', async () => {
  const first = fixture('ambiguous-bind');
  first.setBind(async () => { throw new Error('callback timeout after possible native mutation'); });
  const before = children.length;
  await first.emit('session_start');
  expect(first.facts).toHaveLength(1);
  expect(children).toHaveLength(before);
  await first.emit('session_shutdown', { reason: 'reload' });
  const replacement = fixture('ambiguous-bind');
  await replacement.emit('session_start', { reason: 'reload' });
  await replacement.emit('before_agent_start', { messageType: 'user' });
  expect(replacement.facts).toHaveLength(0);
  expect(children).toHaveLength(before);
  await replacement.emit('session_shutdown');
});

test('body-free validated steering is deduplicated and void or throwing native APIs remain unknown', async () => {
  const item = fixture('steering');
  await item.emit('session_start');
  item.handshake();
  item.notify('offered');
  item.notify('offered');
  await settle();
  expect(item.messages).toHaveLength(1);
  expect(item.messages[0]).toMatchObject({ message: { customType: 'bkpr-inbox', display: true },
    options: { triggerTurn: true, deliverAs: 'steer' } });
  expect(JSON.stringify(item.messages)).not.toContain('PRIVATE_PEER_BODY');
  expect(item.requests.filter(request => request.method === 'wake_outcome')).toEqual([
    expect.objectContaining({ notification_id: 'offered', outcome: expect.objectContaining({ state: 'unknown' }) }),
  ]);
  item.throwDispatch();
  const wake = { batch_id: 'batch', channel_id: 'channel', pending_count: 1, addressed_message_id: 'addressed' };
  item.notify('dispatch-threw', { channel_wake: wake });
  item.notify('dispatch-threw', { channel_wake: wake });
  await settle();
  expect(item.messages).toHaveLength(2);
  expect(item.messages[1].message.content).toBe(JSON.stringify({ channel_wake: wake }));
  expect(item.requests.filter(request => request.method === 'wake_outcome')).toHaveLength(2);
  expect(item.requests.every(request => (request.outcome as Json | undefined)?.state !== 'accepted')).toBe(true);
  item.failOutcome();
  item.notify('outcome-unrecorded');
  await settle();
  expect(item.receiver().killed).toBe(true);
  item.notify('must-not-replay');
  await settle();
  expect(item.messages).toHaveLength(3);
  await item.emit('session_shutdown');
});

test('validated revocation wakes steer only the body-free role pointer and settle once', async () => {
  const item = fixture('role-wake');
  await item.emit('session_start');
  item.handshake();
  const wake = { workspace_id: 'workspace', role: 'coordinator', grant_id: 'tenure', change: 'revoked' };
  const roleNotice = { channel_wake: undefined, role_wake: wake, mode: 'active_turn' };
  item.notify('revoked', roleNotice);
  item.notify('revoked', roleNotice);
  await settle();
  expect(item.messages).toHaveLength(1);
  expect(item.messages[0]).toMatchObject({ message: { content: JSON.stringify({ role_wake: wake }) },
    options: { triggerTurn: true, deliverAs: 'steer' } });
  expect(item.requests).toMatchObject([
    { method: 'wake_validate', notification_id: 'revoked', generation: 1 },
    { method: 'wake_outcome', notification_id: 'revoked', generation: 1, outcome: { state: 'unknown' } },
  ]);
  await item.emit('session_shutdown');
});

test('retirement while validating withdraws the receiver and cannot steer a stale native session', async () => {
  const item = fixture('retirement');
  const gate = Promise.withResolvers<Json>();
  item.setValidate(() => gate.promise);
  await item.emit('session_start');
  item.handshake();
  item.notify('in-flight');
  await settle();
  expect(item.requests).toHaveLength(1);
  await item.emit('session_shutdown', { reason: 'fork' });
  expect(item.receiver().killed).toBe(true);
  gate.resolve({ current: true });
  await settle();
  expect(item.messages).toHaveLength(0);
  expect(item.requests.filter(request => request.method === 'wake_outcome')).toHaveLength(0);
});

test('subscription framing and bounded pending capacity fail closed without native replay', async () => {
  for (const failure of ['before-handshake', 'duplicate-handshake', 'wrong-session', 'oversized-frame', 'capacity']) {
    const item = fixture(`bounds-${failure}`);
    await item.emit('session_start');
    if (failure !== 'before-handshake') item.handshake();
    if (failure === 'duplicate-handshake') item.handshake();
    else if (failure === 'wrong-session') item.notify('wrong-session', { session_id: 'unrelated-root' });
    else if (failure === 'oversized-frame') item.receiver().stdout.write(Buffer.alloc(1024 * 1024 + 1, 65));
    else if (failure === 'capacity') {
      const gate = Promise.withResolvers<Json>();
      item.setValidate(() => gate.promise);
      for (let index = 0; index < 65; index++) item.notify(`pending-${index}`);
      gate.resolve({ current: true });
    } else item.notify('not-enrolled');
    await settle();
    expect(item.receiver().killed).toBe(true);
    expect(item.messages).toHaveLength(0);
    await item.emit('session_shutdown');
  }
});

test('native Pi responses publish every allowance window without provider requests or late callbacks', async () => {
  const item = fixture('passive-usage');
  item.setProvider('openai-codex');
  await item.emit('session_start');
  await item.emit('after_provider_response', { status: 200, headers: {
    'x-codex-primary-used-percent': '34', 'x-codex-primary-reset-at': '2000000000',
    'x-codex-secondary-used-percent': '82', 'x-codex-secondary-reset-at': '2000500000',
  } });
  await settle();
  expect(item.usage.at(-1)).toMatchObject({
    active: [{ provider_id: 'openai-codex', account_id: null }],
    accounts: [{ account: { provider_id: 'openai-codex', account_id: null }, observation: {
      state: 'available', windows: [{ used: 0.34, resets_at_ms: 2000000000000 }, { used: 0.82, resets_at_ms: 2000500000000 }],
    } }],
  });
  expect(item.requests).toEqual([]);
  item.setProvider('anthropic');
  await item.emit('model_select');
  await settle();
  expect(new Set((item.usage.at(-1)!.accounts as { account: { provider_id: string } }[]).map(row => row.account.provider_id))).toEqual(new Set(['openai-codex', 'anthropic']));
  await item.emit('after_provider_response', { headers: { 'x-codex-primary-used-percent': '80' } });
  await settle();
  expect((item.usage.at(-1)!.accounts as { account: { provider_id: string }; observation: Json }[])
    .find(row => row.account.provider_id === 'openai-codex')!.observation).toMatchObject({ windows: [{ used: 0.8 }] });
  await item.emit('session_shutdown');
  const published = item.usage.length;
  await item.emit('after_provider_response', { headers: { 'x-codex-primary-used-percent': '80' } });
  expect(item.usage).toHaveLength(published);
});

test('native committed selectors replace the startup selection without a provider request', async () => {
  const item = fixture('selected-model');
  await item.emit('session_start');
  await item.emit('model_select', { model: { id: 'auto', provider: 'fixture', name: 'Auto' } });
  await settle();
  await item.emit('model_select', { model: { id: 'next', provider: 'fixture' } });
  await settle();
  expect(item.models.at(-1)).toMatchObject({
    conversation: { id: 'native-root-a', source: 'pi_extension', generation: 1 },
    context_id: 'native-root-a', model: { kind: 'selected', id: 'next', provider: 'fixture' },
  });
  expect(item.models.some(value => (value.model as Json | null)?.label === 'Auto')).toBe(true);
  expect(item.requests).toEqual([]);
  await item.emit('session_shutdown');
});

test('native Pi quota observation is independent of conversation binding admission', async () => {
  const item = fixture('quota-without-binding');
  item.setProvider('openai-codex');
  item.setBind(async () => { throw new Error('native binding unavailable'); });
  await item.emit('session_start');
  await item.emit('after_provider_response', { headers: { 'x-codex-primary-used-percent': '34' } });
  await settle();
  expect(item.usage.at(-1)).toMatchObject({
    accounts: [{ observation: { state: 'available', windows: [{ used: 0.34 }] } }],
  });
  expect(item.requests).toEqual([]);
  await item.emit('session_shutdown');
});
