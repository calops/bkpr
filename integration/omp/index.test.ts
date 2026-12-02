import { expect, mock, spyOn, test } from 'bun:test';
import * as childProcess from 'node:child_process';
import { EventEmitter } from 'node:events';
import { PassThrough } from 'node:stream';
import * as nodeTimers from 'node:timers/promises';
import { setImmediate as nextTurn } from 'node:timers/promises';
import { createNativeCallbacks, parseInboxPointer } from '../shared/native.ts';
import type { ProtocolHandler } from '@oh-my-pi/pi-coding-agent/internal-urls';

type Frame = { id?: number; method: string; params: Record<string, unknown> };
type FixtureTool = {
  name: string;
  execute(id: string, args: Record<string, unknown>, signal: AbortSignal | undefined, update: undefined, ctx: FixtureContext): Promise<unknown>;
};
const fixtureSchema = { type: 'object', properties: { detail: { type: 'boolean' } }, additionalProperties: false };
const fixtureInstructions = 'Shared Rust MCP instructions.';
const fixtureResource = 'bkpr://agents/usage';
const resourceHandlers = new Map<string, ProtocolHandler>();
mock.module('@oh-my-pi/pi-ai/utils/schema', () => ({ normalizeSchemaForMCP: (schema: unknown) => schema }));
mock.module('@oh-my-pi/pi-coding-agent/internal-urls', () => ({
  InternalUrlRouter: { instance: () => ({
    getHandler: (name: string) => resourceHandlers.get(name),
    register: (handler: ProtocolHandler) => resourceHandlers.set(handler.scheme, handler),
    unregister: (name: string) => resourceHandlers.delete(name),
  }) },
}));

type FixtureContext = {
  agent: { kind: string };
  sessionManager: { getSessionId(): string };
  ui: { notify(message: string): void };
};
type Handler = (event: Record<string, unknown>, context: FixtureContext) => Promise<unknown>;

type FixtureChild = EventEmitter & {
  stdin: PassThrough;
  stdout: PassThrough;
  stderr: PassThrough;
  killed: boolean;
  closed: boolean;
  finish(code?: number): void;
  kill(): boolean;
};
type FixtureTimer = { delay: number | undefined; fire(): void };
type Fixture = {
  commands: string[][];
  subscribers: FixtureChild[];
  requests: Record<string, unknown>[];
  callbacks: FixtureChild[];
  facts: { command: string; child: FixtureChild; event?: Record<string, unknown> }[];
  mcpChildren: FixtureChild[];
  frames: Frame[];
  tools: FixtureTool[];
  occupiedTools: string[];
  suspended: boolean;
  holdTools: boolean;
  context(kind?: string): FixtureContext;
  reply(id: number, reply: Record<string, unknown>): void;
  messages: { content: string; details: unknown }[];
  warnings: string[];
  timers: Map<unknown, FixtureTimer>;
  callbackResponse?: string;
  holdCallback?: string | true;
  holdFact?: string;
  deferSubscriberClose?: boolean;
  callbackKills: number;
  session: string;
  emit(event: string, value?: Record<string, unknown>, kind?: string): Promise<unknown>;
};

async function withFixture(run: (fixture: Fixture) => Promise<void>, managed = true): Promise<void> {
  const handlers = new Map<string, Handler>();
  const fixture: Fixture = {
    commands: [], subscribers: [], requests: [], callbacks: [], facts: [], messages: [], warnings: [],
    mcpChildren: [], frames: [], tools: [], occupiedTools: [], holdTools: false, suspended: false,
    timers: new Map(), callbackKills: 0, session: 'native-one',
    context(kind = 'main') {
      return { agent: { kind }, sessionManager: { getSessionId: () => fixture.session },
        ui: { notify(message: string) { fixture.warnings.push(message); } } };
    },
    async emit(event, value = {}, kind = 'main') {
      return handlers.get(event)?.(value, fixture.context(kind));
    },
    reply(id, reply) {
      const frame = JSON.stringify({ jsonrpc: '2.0', id, ...reply }) + '\n';
      const stdout = fixture.mcpChildren.at(-1)!.stdout;
      stdout.write(frame.slice(0, 7));
      stdout.write(frame.slice(7));
    },
  };
  let generation = 0;
  const realSpawn = childProcess.spawn;
  const spawnFixture = (program: string, args: string[], options: childProcess.SpawnOptions) => {
    if (program !== '/private/fixture/bkpr') return realSpawn(program, args, options);
    fixture.commands.push(args);
    const command = args[1];
    const child: FixtureChild = Object.assign(new EventEmitter(), {
      stdin: new PassThrough(), stdout: new PassThrough(), stderr: new PassThrough(), killed: false, closed: false,
      finish(code = 0) {
        if (this.closed) return;
        this.closed = true;
        this.emit('close', code);
      },
      kill() {
        this.killed = true;
        if (command === 'agent') fixture.callbackKills += 1;
        if (command !== 'agent-subscribe' || !fixture.deferSubscriberClose) queueMicrotask(() => child.finish());
        return true;
      },
    });
    if (command === 'agent-subscribe') {
      fixture.subscribers.push(child);
      // A same-binding native registration can return the same receiver ID after restart.
      queueMicrotask(() => child.stdout.write('{"receiver_id":"receiver"}\n'));
    } else if (command === 'agent') {
      fixture.callbacks.push(child);
      let input = '';
      child.stdin.on('data', chunk => { input += chunk.toString(); });
      child.stdin.on('end', () => {
        const request = JSON.parse(input);
        fixture.requests.push(request);
        if (fixture.holdCallback === true ||
            (fixture.holdCallback !== undefined && fixture.holdCallback === request.method)) return;
        child.stdout.write(fixture.callbackResponse ?? JSON.stringify(request.method === 'wake_validate' ? { current: true } : {}) + '\n');
        child.finish();
      });
    } else if (command === 'event') {
      let input = '';
      child.stdin.on('data', chunk => { input += chunk.toString(); });
      child.stdin.on('end', () => {
        const event = JSON.parse(input);
        fixture.facts.push({ command: event.kind, child, event });
        if (fixture.holdFact === event.kind) return;
        child.stdout.write(JSON.stringify({
          accepted: true, binding: { conversation: { id: event.conversation_id, source: event.source, generation: ++generation } },
        }) + '\n');
        child.finish();
      });
    } else if (command === 'mcp') {
      fixture.mcpChildren.push(child);
      expect(args).toEqual(['capture', 'mcp', '--harness', 'omp']);
      expect(options.env?.BKPR_CAPTURE_TOKEN).toBe('private-fixture-capability');
      child.stdin.on('data', chunk => {
        const frame: Frame = JSON.parse(chunk.toString());
        fixture.frames.push(frame);
        if (frame.id === undefined) return;
        const id = frame.id;
        const result = (() => {
          switch (frame.method) {
            case 'initialize':
              return { protocolVersion: '2025-11-25', serverInfo: { name: 'bkpr' }, instructions: fixtureInstructions };
            case 'tools/list':
              return { tools: [{ name: 'whoami', description: 'Shared whoami', inputSchema: fixtureSchema, annotations: { readOnlyHint: true } }] };
            case 'resources/list':
              return { resources: [{ uri: fixtureResource, name: 'Agent usage', mimeType: 'text/plain' }] };
            case 'resources/read':
              return { contents: [{ uri: frame.params.uri, mimeType: 'text/plain', text: 'Rust resource text' }] };
            case 'tools/call':
              return fixture.holdTools ? undefined : {
                content: [{ type: 'text', text: '{"launch":"id"}' }], structuredContent: { launch: 'id' }, isError: false,
              };
            default:
              throw new Error(`unexpected MCP request ${frame.method}`);
          }
        })();
        if (result !== undefined) queueMicrotask(() => fixture.reply(id, { result }));
      });
    } else {
      fixture.facts.push({ command, child });
      if (fixture.holdFact !== command) queueMicrotask(() => child.finish());
    }
    return child;
  };
  const spawn = spyOn(childProcess, 'spawn').mockImplementation(spawnFixture as typeof childProcess.spawn);
  const schedule = spyOn(nodeTimers, 'setTimeout').mockImplementation((delay, value, options) =>
    new Promise((resolve, reject) => {
      const signal = options?.signal;
      const abort = () => {
        fixture.timers.delete(timer);
        reject(signal?.reason);
      };
      const timer = { delay, fire() {
        if (!fixture.timers.delete(timer)) return;
        signal?.removeEventListener('abort', abort);
        resolve(value);
      } };
      fixture.timers.set(timer, timer);
      if (signal?.aborted) abort();
      else signal?.addEventListener('abort', abort, { once: true });
    }));
  resourceHandlers.clear();
  const launchKey = (key: string) => key.startsWith('BKPR_CAPTURE_') || key.startsWith('BKPR_AGENT_') ||
    key === 'BKPR_SOCKET' || key === 'BKPR_PANE_ID' || key === 'BKPR_INTEGRATION_FILE';
  const previous = Object.fromEntries(Object.entries(process.env).filter(([key]) => launchKey(key)));
  for (const key of Object.keys(previous)) delete process.env[key];
  if (managed) Object.assign(process.env, {
    BKPR_CAPTURE_HARNESS: 'omp', BKPR_CAPTURE_PROGRAM: '/private/fixture/bkpr',
    BKPR_CAPTURE_TOKEN: 'private-fixture-capability', BKPR_CAPTURE_LAUNCH_ID: 'private-fixture-launch',
    BKPR_PANE_ID: 'private-fixture-pane', BKPR_SOCKET: '/private/fixture/socket',
  });
  const api = {
    on(event: string, handler: Handler) { handlers.set(event, handler); },
    sendMessage(message: { content: string; details: unknown }) { fixture.messages.push(message); },
    getAllTools() { return [...(fixture.suspended ? [] : fixture.tools), ...fixture.occupiedTools.map(name => ({ name }))]; },
    registerTool(tool: FixtureTool) { fixture.tools.push(tool); },
  };
  try {
    // Load the extension after installing the native API and subprocess boundaries.
    const { default: extension } = await import('./index');
    await extension(api as unknown as Parameters<typeof extension>[0]);
    await run(fixture);
  } finally {
    try {
      fixture.deferSubscriberClose = false;
      for (const child of fixture.subscribers) if (child.killed) child.finish();
      if (handlers.has('session_shutdown')) await fixture.emit('session_shutdown');
    } finally {
      for (const key of Object.keys(process.env)) if (launchKey(key)) delete process.env[key];
      Object.assign(process.env, previous);
      resourceHandlers.clear();
      schedule.mockRestore();
      spawn.mockRestore();
    }
  }
}

function notify(child: FixtureChild, session: string, generation: number, id = 'notice'): void {
  child.stdout.write(JSON.stringify({ notification: {
    notification_id: id, generation, session_id: session,
    channel_wake: { batch_id: id, channel_id: 'channel', pending_count: 2 },
    text: 'PRIVATE_PEER_BODY',
  } }) + '\n');
}

async function settle(): Promise<void> {
  await nextTurn();
  await nextTurn();
}

test('native root prompt facts and batched wake pointers remain body-free and launch-scoped', async () => withFixture(async fixture => {
  const { commands, requests, messages, warnings } = fixture;
  await fixture.emit('session_start');
  await fixture.emit('before_agent_start', { reason: 'revive', prompt: 'PRIVATE_PROMPT' });
  expect(commands.filter(args => args[1] === 'prompt-submitted')).toHaveLength(0);
  await fixture.emit('before_agent_start', { reason: 'prompt', prompt: 'PRIVATE_PROMPT' }, 'subagent');
  expect(commands.filter(args => args[1] === 'prompt-submitted')).toHaveLength(0);
  for (let index = 0; index < 2; index += 1) {
    await fixture.emit('before_agent_start', { reason: 'prompt', prompt: 'PRIVATE_PROMPT' });
  }
  expect(commands.filter(args => args[1] === 'prompt-submitted')).toHaveLength(1);
  notify(fixture.subscribers[0], 'native-one', 1);
  await settle();
  expect(messages).toHaveLength(1);
  expect(messages[0].content).toBe(JSON.stringify({
    channel_wake: { batch_id: 'notice', channel_id: 'channel', pending_count: 2 },
  }));
  expect(requests.find(request => request.method === 'wake_outcome')).toMatchObject({
    notification_id: 'notice', outcome: { state: 'unknown' },
  });
  const wake = { batch_id: 'batch', channel_id: 'channel', pending_count: 3 };
  fixture.subscribers[0].stdout.write(JSON.stringify({ notification: {
    notification_id: 'channel-notice', generation: 2, session_id: 'native-one',
    channel_wake: wake, text: 'PRIVATE_PEER_BODY', recipients: ['PRIVATE_RECIPIENT'],
  } }) + '\n');
  await settle();
  expect(messages).toHaveLength(2);
  expect(messages[1].content).toBe(JSON.stringify({ channel_wake: wake }));
  expect(requests.slice(-2)).toMatchObject([
    { method: 'wake_validate', notification_id: 'channel-notice', generation: 2 },
    { method: 'wake_outcome', notification_id: 'channel-notice', generation: 2, outcome: { state: 'unknown' } },
  ]);
  const roleWake = { workspace_id: 'workspace', role: 'coordinator', grant_id: 'tenure', change: 'granted' };
  fixture.subscribers[0].stdout.write(JSON.stringify({ notification: {
    notification_id: 'role-notice', generation: 3, session_id: 'native-one',
    role_wake: { ...roleWake, body: 'PRIVATE_PEER_BODY' }, recipients: ['PRIVATE_RECIPIENT'],
  } }) + '\n');
  await settle();
  expect(messages).toHaveLength(3);
  expect(messages[2].content).toBe(JSON.stringify({ role_wake: roleWake }));
  expect(requests.slice(-2)).toMatchObject([
    { method: 'wake_validate', notification_id: 'role-notice', generation: 3 },
    { method: 'wake_outcome', notification_id: 'role-notice', generation: 3, outcome: { state: 'unknown' } },
  ]);
  fixture.session = 'native-two';
  await fixture.emit('session_switch');
  await fixture.emit('before_agent_start', { reason: 'prompt', prompt: 'PRIVATE_PROMPT' });
  expect(commands.filter(args => args[1] === 'prompt-submitted')).toHaveLength(1);
  expect(JSON.stringify({ commands, requests, messages })).not.toContain('PRIVATE_PROMPT');
  expect(warnings).toEqual([]);

  const validPointer = { notification_id: 'notice', generation: 1, session_id: 'native-two', channel_wake: wake };
  expect(parseInboxPointer({ ...validPointer, text: 'PRIVATE_PEER_BODY' })).toEqual(validPointer);
  for (const invalid of [
    null, [], { ...validPointer, notification_id: '\x1bsecret' },
    { ...validPointer, notification_id: 'x'.repeat(513) },
    { ...validPointer, generation: Number.MAX_SAFE_INTEGER + 1 },
    { ...validPointer, session_id: '' },
    { ...validPointer, session_id: '\n' },
    { ...validPointer, channel_wake: undefined },
    { ...validPointer, channel_wake: { ...wake, pending_count: 0 } },
    { ...validPointer, channel_wake: null },
    { ...validPointer, channel_wake: { ...wake, pending_count: 0x100000000 } },
    { ...validPointer, channel_wake: { ...wake, addressed_message_id: '\x1bsecret' } },
  ]) expect(() => parseInboxPointer(invalid)).toThrow();
  const rolePointer = { notification_id: 'role-notice', generation: 2, session_id: 'native-two', role_wake: roleWake };
  for (const invalid of [
    { ...rolePointer, channel_wake: wake },
    { ...rolePointer, role_wake: null },
    { ...rolePointer, role_wake: { ...roleWake, workspace_id: 'é'.repeat(129) } },
    { ...rolePointer, role_wake: { ...roleWake, role: 'unknown' } },
    { ...rolePointer, role_wake: { ...roleWake, grant_id: '\x1btenure' } },
    { ...rolePointer, role_wake: { ...roleWake, change: 'expired' } },
  ]) expect(() => parseInboxPointer(invalid)).toThrow();

  process.env.BKPR_CAPTURE_HARNESS = 'omp';
  process.env.BKPR_CAPTURE_PROGRAM = '/private/fixture/bkpr';
  process.env.BKPR_CAPTURE_TOKEN = 'private-fixture-capability';
  expect(createNativeCallbacks('opencode')).toBeUndefined();
  expect(process.env.BKPR_CAPTURE_TOKEN).toBe('private-fixture-capability');
  const native = createNativeCallbacks('omp')!;
  expect(native.environment.BKPR_CAPTURE_TOKEN).toBe('private-fixture-capability');
  expect(process.env.BKPR_CAPTURE_TOKEN).toBeUndefined();
  const beforeDispatch = commands.length;
  await expect(native.request({ text: 'x'.repeat(1024 * 1024) })).rejects.toThrow('request exceeds limit');
  const cancelled = new AbortController();
  cancelled.abort();
  await expect(native.request({}, cancelled.signal)).rejects.toThrow('cancelled before dispatch');
  expect(commands).toHaveLength(beforeDispatch);
  for (const response of ['{}', '{}\n{}\n', '{}\n\n', '[]\n', 'not-json\n']) {
    fixture.callbackResponse = response;
    await expect(native.request({})).rejects.toThrow('invalid native callback response');
  }
  fixture.callbackResponse = 'x'.repeat(8 * 1024 * 1024 + 1);
  const killsBeforeLimit = fixture.callbackKills;
  await expect(native.request({})).rejects.toThrow('response exceeds limit');
  expect(fixture.callbackKills).toBe(killsBeforeLimit + 1);
  fixture.holdCallback = true;
  const dispatched = new AbortController();
  const pending = native.request({}, dispatched.signal);
  const killsBeforeAbort = fixture.callbackKills;
  dispatched.abort();
  await expect(pending).rejects.toThrow('mutation outcome unknown, do not replay');
  expect(fixture.callbackKills).toBe(killsBeforeAbort + 1);
}));

test('unexpected exit restarts the same binding without replaying claims or asides', async () => withFixture(async fixture => {
  const { requests, subscribers, timers, messages, commands } = fixture;
  await fixture.emit('session_start');
  const original = subscribers[0];
  notify(original, 'native-one', 1, 'offered');
  await settle();
  expect(messages).toHaveLength(1);

  fixture.holdCallback = 'wake_validate';
  notify(original, 'native-one', 2, 'validating');
  await settle();
  const validating = fixture.callbacks.at(-1)!;
  expect(requests.at(-1)).toMatchObject({ method: 'wake_validate', notification_id: 'validating' });

  original.emit('exit', 1);
  notify(original, 'native-one', 4, 'old-pipe');
  await settle();
  expect(validating.killed).toBe(true);
  expect(timers.size).toBe(0);
  original.finish(1);
  notify(original, 'native-one', 5, 'old-pipe');
  await fixture.emit('turn_end');
  expect(subscribers).toHaveLength(1);
  const [retry] = timers.values();
  expect(retry.delay).toBe(250);
  fixture.holdCallback = undefined;
  retry.fire();
  await settle();

  expect(fixture.facts.filter(fact => fact.command === 'bind').map(fact => fact.event)).toEqual([
    { kind: 'bind', source: 'omp_extension', conversation_id: 'native-one' },
  ]);
  expect(commands.filter(args => args[1] === 'agent-subscribe')).toEqual([
    ['capture', 'agent-subscribe', 'native-one'], ['capture', 'agent-subscribe', 'native-one'],
  ]);
  original.stdout.write('{"receiver_id":"stale-receiver"}\n');
  notify(original, 'native-one', 6, 'retired-process');
  validating.stdout.write('{"current":true}\n');
  notify(subscribers[1], 'native-one', 1, 'offered');
  notify(subscribers[1], 'native-one', 2, 'validating');
  notify(subscribers[1], 'foreign-session', 4, 'foreign');
  notify(subscribers[1], 'native-one', 3, 'fresh');
  notify(subscribers[1], 'native-one', 3, 'fresh');
  await settle();
  expect(requests.map(request => [request.method, request.notification_id])).toEqual([
    ['wake_validate', 'offered'], ['wake_outcome', 'offered'], ['wake_validate', 'validating'],
    ['wake_validate', 'fresh'], ['wake_outcome', 'fresh'],
  ]);
  expect(requests.at(-1)).toMatchObject({
    receiver_id: 'receiver', generation: 3, outcome: { state: 'unknown' },
  });
  expect(messages.map(message => message.details)).toEqual([{ id: 'offered', generation: 1 }, { id: 'fresh', generation: 3 }]);
}));

test('fail-fast subscribers stop at the retry cap and only a real prompt rearms the same binding', async () => withFixture(async fixture => {
  const { commands, subscribers, timers, warnings } = fixture;
  await fixture.emit('session_start');
  await fixture.emit('before_agent_start', { reason: 'prompt' });
  subscribers[0].emit('error', new Error('fixture spawn error'));
  expect(timers.size).toBe(0);
  subscribers[0].finish(1);
  await fixture.emit('before_agent_start', { reason: 'prompt' });
  expect(subscribers).toHaveLength(1);
  for (const delay of [250, 500, 1000, 2000, 4000]) {
    expect([...timers.values()].map(timer => timer.delay)).toEqual([delay]);
    const [retry] = timers.values();
    retry.fire();
    await settle(); // Even a successful handshake is not permission for an unbounded restart loop.
    subscribers.at(-1)!.finish(1);
  }
  expect(subscribers).toHaveLength(6);
  expect(timers.size).toBe(0);
  expect(warnings).toHaveLength(2);
  expect(warnings[1]).toContain('recovery exhausted');
  await fixture.emit('turn_end');
  await fixture.emit('before_agent_start', { reason: 'revive' });
  await fixture.emit('before_agent_start', { reason: 'prompt' }, 'subagent');
  expect(subscribers).toHaveLength(6);
  await fixture.emit('before_agent_start', { reason: 'prompt' });
  expect(subscribers).toHaveLength(7);
  expect(fixture.facts.filter(fact => fact.command === 'bind')).toHaveLength(1);
  expect(commands.filter(args => args[1] === 'prompt-submitted')).toHaveLength(1);
  subscribers.at(-1)!.finish(1);
  expect([...timers.values()].map(timer => timer.delay)).toEqual([250]);
}));

test('rebind and shutdown discard timers, drain the prior child, and cancel ambiguous outcomes', async () => withFixture(async fixture => {
  const { subscribers, requests, timers, messages } = fixture;
  await fixture.emit('session_start');
  subscribers[0].finish(1);
  const [oldRetry] = timers.values();
  fixture.session = 'native-two';
  await fixture.emit('session_switch');
  expect(timers.size).toBe(0);
  oldRetry.fire();
  expect(subscribers).toHaveLength(2);

  fixture.holdCallback = 'wake_outcome';
  const second = subscribers[1];
  notify(second, 'native-two', 1, 'ambiguous');
  await settle();
  const outcome = fixture.callbacks.at(-1)!;
  expect(requests.at(-1)).toMatchObject({ method: 'wake_outcome', outcome: { state: 'unknown' } });
  expect(messages).toHaveLength(1);
  fixture.deferSubscriberClose = true;
  fixture.session = 'native-three';
  const switching = fixture.emit('session_branch');
  notify(second, 'native-three', 2, 'stale-new-session');
  await settle();
  expect(second.killed).toBe(true);
  expect(outcome.killed).toBe(true);
  expect(subscribers).toHaveLength(2);
  expect(messages).toHaveLength(1);
  second.finish();
  await switching;
  expect(subscribers).toHaveLength(3);
  expect(timers.size).toBe(0);

  subscribers[2].finish(1);
  const [shutdownRetry] = timers.values();
  await fixture.emit('session_shutdown');
  expect(timers.size).toBe(0);
  shutdownRetry.fire();
  await fixture.emit('turn_end');
  expect(subscribers).toHaveLength(3);
  expect(requests).toHaveLength(2);
}));

test('rebind cancels a pending old bind and shutdown cancels the active child and prompt fact', async () => withFixture(async fixture => {
  const { facts, subscribers, timers, warnings } = fixture;
  fixture.holdFact = 'bind';
  const starting = fixture.emit('session_start');
  await settle();
  expect(subscribers).toHaveLength(0);
  expect(facts.map(fact => fact.command)).toEqual(['bind']);
  fixture.holdFact = undefined;
  fixture.session = 'native-two';
  await fixture.emit('session_switch');
  await starting;
  expect(facts[0].child.killed).toBe(true);
  expect(subscribers).toHaveLength(1);

  fixture.holdFact = 'prompt-submitted';
  const prompting = fixture.emit('before_agent_start', { reason: 'prompt' });
  await settle();
  expect(facts.at(-1)?.command).toBe('prompt-submitted');
  await fixture.emit('session_shutdown');
  await prompting;
  expect(subscribers[0].killed).toBe(true);
  expect(facts.at(-1)?.child.killed).toBe(true);
  expect(timers.size).toBe(0);
  expect(warnings).toEqual([]);
}));

test('only the managed root registers one native catalog and reads the shared instructions and resource', async () => withFixture(async fixture => {
  await fixture.emit('session_start', {}, 'subagent');
  expect(fixture.commands).toEqual([]);
  expect(fixture.tools).toEqual([]);
  await Promise.all([fixture.emit('session_start'), fixture.emit('session_start')]);
  expect(fixture.mcpChildren).toHaveLength(1);
  expect(fixture.frames.map(frame => frame.method)).toEqual([
    'initialize', 'notifications/initialized', 'tools/list', 'resources/list',
  ]);
  expect(fixture.tools).toHaveLength(1);
  const [tool] = fixture.tools;
  expect(tool).toMatchObject({
    name: 'mcp__bkpr_whoami', description: 'Shared whoami', parameters: fixtureSchema,
    loadMode: 'discoverable', approval: 'write', mcpServerName: 'bkpr', mcpToolName: 'whoami', mcpReadOnlyHint: true,
  });
  expect(process.env.BKPR_CAPTURE_TOKEN).toBeUndefined();
  await expect(fixture.emit('before_agent_start', { reason: 'revive', systemPrompt: ['Native'] })).resolves.toEqual({
    systemPrompt: ['Native', fixtureInstructions],
  });
  expect(await fixture.emit('before_agent_start', { reason: 'revive', systemPrompt: [fixtureInstructions] })).toBeUndefined();
  expect(await fixture.emit('before_agent_start', { reason: 'revive', systemPrompt: ['Child'] }, 'subagent')).toBeUndefined();
  await expect(tool.execute('child', {}, undefined, undefined, fixture.context('subagent'))).rejects.toThrow('live root');
  expect(fixture.frames).toHaveLength(4);
  await expect(tool.execute('root', { detail: true }, undefined, undefined, fixture.context())).resolves.toMatchObject({
    content: [{ type: 'text', text: '{"launch":"id"}' }],
    details: { structuredContent: { launch: 'id' } }, isError: false,
  });
  expect(fixture.frames.at(-1)).toMatchObject({
    method: 'tools/call', params: {
      name: 'whoami', arguments: { detail: true },
      _meta: { 'bkpr/ompConversation': { id: 'native-one', source: 'omp_extension', generation: 1 } },
    },
  });
  const resource = resourceHandlers.get('bkpr')!;
  const url = Object.assign(new URL(fixtureResource), { rawHost: 'agents' });
  await expect(resource.resolve(url, { sessionId: 'native-one' })).resolves.toMatchObject({
    url: fixtureResource, content: 'Rust resource text', contentType: 'text/plain',
  });
  const beforeDenied = fixture.frames.length;
  await expect(resource.resolve(url, { sessionId: 'child' })).rejects.toThrow('resource unavailable');
  await expect(resource.resolve(Object.assign(new URL('bkpr://other/usage'), { rawHost: 'other' }), {
    sessionId: 'native-one',
  })).rejects.toThrow('resource unavailable');
  fixture.suspended = true;
  await expect(resource.resolve(url, { sessionId: 'native-one' })).rejects.toThrow('resource unavailable');
  await expect(tool.execute('suspended', {}, undefined, undefined, fixture.context())).rejects.toThrow('live root');
  fixture.suspended = false;
  expect(fixture.frames).toHaveLength(beforeDenied);
  await fixture.emit('session_shutdown');
  expect(fixture.mcpChildren[0].closed).toBe(true);
  expect(resourceHandlers.has('bkpr')).toBe(false);
}));

test('native Omp calls cancel by request ID and preserve Rust receipts, errors and exact binding generations', async () => withFixture(async fixture => {
  await fixture.emit('session_start');
  const [tool] = fixture.tools;
  const already = AbortSignal.abort();
  await expect(tool.execute('before', {}, already, undefined, fixture.context())).rejects.toThrow('before dispatch');
  expect(fixture.frames.filter(frame => frame.method === 'tools/call')).toHaveLength(0);

  fixture.holdTools = true;
  const cancel = new AbortController();
  const finalReceipt = tool.execute('receipt', {}, cancel.signal, undefined, fixture.context());
  await settle();
  const first = fixture.frames.at(-1)!;
  cancel.abort();
  expect(fixture.frames.at(-1)).toMatchObject({ method: 'notifications/cancelled', params: { requestId: first.id } });
  fixture.reply(first.id!, { result: {
    content: [{ type: 'text', text: '{"completed":true}' }], structuredContent: { completed: true }, isError: false,
  } });
  await expect(finalReceipt).resolves.toMatchObject({ details: { structuredContent: { completed: true } }, isError: false });

  const stale = tool.execute('stale', {}, undefined, undefined, fixture.context());
  await settle();
  const old = fixture.frames.at(-1)!;
  fixture.session = 'native-two';
  await fixture.emit('session_switch');
  expect(fixture.frames.at(-1)).toMatchObject({ method: 'notifications/cancelled', params: { requestId: old.id } });
  fixture.session = 'native-one';
  await fixture.emit('session_switch');
  fixture.reply(old.id!, { result: {
    content: [{ type: 'text', text: 'Rust cancellation outcome' }], structuredContent: { outcome_unknown: true }, isError: true,
  } });
  await expect(stale).resolves.toMatchObject({
    content: [{ type: 'text', text: 'Error: Rust cancellation outcome' }],
    details: { structuredContent: { outcome_unknown: true } }, isError: true,
  });
  fixture.holdTools = false;
  await tool.execute('new', {}, undefined, undefined, fixture.context());
  expect(fixture.frames.at(-1)?.params._meta).toEqual({
    'bkpr/ompConversation': { id: 'native-one', source: 'omp_extension', generation: 3 },
  });
  expect(fixture.mcpChildren).toHaveLength(1);
  expect(fixture.frames.filter(frame => frame.method === 'tools/call')).toHaveLength(3);
}));

test('MCP disconnection fails an in-flight call without replay or restarting the child', async () => withFixture(async fixture => {
  await fixture.emit('session_start');
  fixture.holdTools = true;
  const [tool] = fixture.tools;
  const call = tool.execute('ambiguous', {}, undefined, undefined, fixture.context());
  await settle();
  expect(fixture.frames.at(-1)?.method).toBe('tools/call');
  fixture.mcpChildren[0].finish(1);
  await expect(call).rejects.toThrow('outcome unknown, do not replay');
  await expect(tool.execute('later', {}, undefined, undefined, fixture.context())).rejects.toThrow('unavailable before dispatch');
  expect(fixture.mcpChildren).toHaveLength(1);
  expect(fixture.frames.filter(frame => frame.method === 'tools/call')).toHaveLength(1);
}));

test('native name collision never replaces an existing tool or starts duplicate registrations', async () => withFixture(async fixture => {
  fixture.occupiedTools.push('mcp__bkpr_whoami');
  await fixture.emit('session_start');
  await fixture.emit('session_start');
  expect(fixture.tools).toEqual([]);
  expect(resourceHandlers.size).toBe(0);
  expect(fixture.mcpChildren).toHaveLength(1);
  expect(fixture.mcpChildren[0].closed).toBe(true);
  expect(fixture.warnings).toEqual([expect.stringContaining('Bkpr tool name already registered: mcp__bkpr_whoami')]);
}));

test('unmanaged Omp installs no live tools, callbacks or resource handlers', async () => withFixture(async fixture => {
  await fixture.emit('session_start');
  await fixture.emit('before_agent_start', { reason: 'prompt', systemPrompt: ['Native'] });
  expect(fixture.commands).toEqual([]);
  expect(fixture.tools).toEqual([]);
  expect(resourceHandlers.size).toBe(0);
}, false));
