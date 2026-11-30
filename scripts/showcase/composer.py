#!/usr/bin/env python3
"""Exercise a real Kitty paste into local and SSH channel drafts using a private Pi reader.

nix develop .#showcase --command python3 scripts/showcase/composer.py \
    --pair target/debug --evidence target/smoke/composer
"""
from __future__ import annotations

import argparse
from collections import Counter
from contextlib import ExitStack
from dataclasses import replace
import json
import os
from pathlib import Path
import shlex
import shutil
import socket
import signal
import sys
import tempfile

from PIL import Image, ImageChops

sys.dont_write_bytecode = True
from attachments import artifacts, drop_namespace_capabilities, require
from capture import Host, Session, native_process, spawn_spec, start_ssh
from provider import ScriptedProvider, native_harness, prepare_pi_profile
from runtime import (Changes, OwnedProcesses, digest, enter_namespace, native, private_environment,
                     start_display, supervise_namespace, wait_path, write_json)


class Surface:
    def __init__(self, owned, tools, root, client):
        self.owned, self.tools, self.root = owned, tools, root
        self.listen, self.output, self.input = (root / name for name in ('kitty', 'terminal.out', 'terminal.in'))
        options = dict(allow_remote_control='socket-only', confirm_os_window_close='0', remember_window_size='no',
                       hide_window_decorations='yes', window_padding_width='0', initial_window_width='140c',
                       initial_window_height='44c', font_family=owned.env.get('SHOWCASE_FONT', 'monospace'))
        self.terminal = owned.start('kitty', [tools['kitty'], '--config', 'NONE', '--listen-on', f'unix:{self.listen}',
            *(arg for key, value in options.items() for arg in ('-o', f'{key}={value}')), tools['script'], '--quiet',
            '--return', '--flush', '--echo', 'never', '--log-out', self.output, '--log-in', self.input,
            '--command', shlex.join(map(str, client))], cwd=root)
        wait_path(self.listen)
        wait_path(self.output)
        self.window = self.rc('ls')
        self.window = json.loads(self.window)[0]['platform_window_id']

    def rc(self, *args):
        return self.owned.command([self.tools['kitty'], '@', '--to', f'unix:{self.listen}', *args]).stdout.decode()

    def screen(self, predicate, label):
        with Changes([self.output]) as changes:
            def observe():
                require(self.terminal.poll() is None, 'Kitty exited before content readiness')
                text = self.rc('get-text', '--extent', 'screen')
                self.last_screen = text
                return text if predicate(text) else None
            try:
                return changes.until(observe, label, timeout=25)
            except TimeoutError:
                print(self.last_screen, file=sys.stderr)
                raise

    def key(self, keys):
        self.owned.command([self.tools['xdotool'], 'windowfocus', '--sync', self.window, 'key', '--clearmodifiers', keys])

    def click(self, label):
        text = self.screen(lambda s: label in s, label)
        row, line = next((i, line) for i, line in enumerate(text.splitlines()) if label in line)
        grid = json.loads(self.rc('ls'))[0]['tabs'][0]['windows'][0]
        bounds = dict(line.split('=', 1) for line in self.owned.command([self.tools['xdotool'], 'getwindowgeometry',
                      '--shell', self.window]).stdout.decode().splitlines() if '=' in line)
        x = int((line.index(label) + 1.5) * int(bounds['WIDTH']) / grid['columns'])
        y = int((row + .5) * int(bounds['HEIGHT']) / grid['lines'])
        self.owned.command([self.tools['xdotool'], 'mousemove', '--window', self.window, x, y, 'click', '1'])

    def clipboard(self, mime, data, label):
        source = self.root / f'clipboard-{label}'
        source.write_bytes(data)
        clip = [self.tools['xclip'], '-selection', 'clipboard', '-target', mime]
        self.owned.start(f'xclip-{label}', [*clip, '-in', '-verbose', source])
        log = self.owned.evidence / f'xclip-{label}.log'
        with Changes([log]) as changes:
            changes.until(lambda: 'Waiting for selection' in log.read_text(), 'private X clipboard owner')
        require(self.owned.command([*clip, '-out']).stdout == data, 'wrong X clipboard owner or data')

    def paste(self, mime, data, label):
        self.clipboard(mime, data, label)
        self.key('ctrl+shift+v')

    def capture(self, label):
        self.owned.command([self.tools['import'], '-window', self.window, self.owned.evidence / f'{label}.png'])
        (self.owned.evidence / f'{label}.txt').write_text(self.rc('get-text', '--extent', 'screen'))


def scenario(root, evidence, pair, route, bootstrap, xclip, png_preview):
    evidence.mkdir(mode=0o700)
    dirs = {name: root / name for name in ('client', 'server')}
    for d in dirs.values():
        d.mkdir(mode=0o700)
    envs = {name: private_environment(d, dict(os.environ)) for name, d in dirs.items()}
    env = envs['client']
    host_env = env if route == 'local' else envs['server']
    tools = {name: native(name) for name in ('kitty', 'Xvfb', 'ssh-keygen', 'sshd', 'bash', 'env', 'script', 'xdotool', 'import', 'sha256sum')}
    tools['xclip'] = native(xclip)
    pi = native_harness('pi')
    bin_dir = root / 'bin'
    bin_dir.mkdir(mode=0o700)
    for name, path in {'bkpr': pair / 'bkpr', 'bkprd': pair / 'bkprd', 'pi': pi}.items():
        (bin_dir / name).symlink_to(path)
    for e in envs.values():
        e.update(PATH=f"{bin_dir}:{e['PATH']}", SHELL=str(tools['bash']), PI_OFFLINE='1', PI_TELEMETRY='0', PI_SKIP_VERSION_CHECK='1')
    owned = OwnedProcesses(env, evidence)
    results = {'route': route, 'pair': {name: digest(pair / name) for name in ('bkpr', 'bkprd')}, 'passed': False}
    try:
        with ExitStack() as exits:
            provider = ScriptedProvider(root / 'fake-model')
            exits.callback(provider.close)
            prepare_pi_profile(Path(host_env['HOME']), {'reader': provider.base_url}, default='reader')
            host = Host('files', host_env, pair, owned, root)
            session = Session('composer', host, root)
            session.start()
            exits.callback(host.stop)
            exits.callback(session.stop)
            client = [pair / 'bkpr']
            if route == 'ssh':
                config, helper, facts = start_ssh(owned, tools, root, host_env, pair)
                results['ssh'] = facts
                client += ['-s', 'forgebox:composer', '--ssh-config', config, '--remote-bkpr-bin', helper]
            else:
                client += ['-s', 'composer', '--bkprd', pair / 'bkprd']
            spec = spawn_spec([pair / 'bkpr', 'run', 'pi', '--model', 'reader/pi', '--thinking', 'off', '--', 'Inspect the fixture channel.'], root, host_env, 'Fixture reader')
            session.request('workspace_create', name='Artifacts', initial=spec)
            def binding(snapshot):
                for pane in snapshot['panes']:
                    managed = (pane.get('harness') or {}).get('managed') or {}
                    if (managed.get('conversation') or {}).get('source') == 'pi_extension':
                        native_process(pane, pi)
                        return managed['launch_id']
                return None
            bound = session.wait(binding, 'Verified native Pi conversation', timeout=45)
            calls = Counter()
            def call(tool, **args):
                calls[tool] += 1
                provider.tool('pi', tool, args, pi_envelope=True)
                envelope = provider.wait_result('pi', tool, calls[tool], timeout=30)
                require(not envelope['isError'], f'{tool} failed: {envelope["structuredContent"]}')
                return envelope['structuredContent']
            require(call('whoami')['launch_id'] == bound, 'MCP authority differs from pane binding')
            channel = next(c['id'] for c in call('channel_list')['channels'] if c['name'] == '#desk')
            env['DISPLAY'] = start_display(owned, tools)
            surface = Surface(owned, tools, root, client)
            surface.click('Artifacts')
            surface.screen(lambda t: '#desk' in t, 'Opened real workspace channel')
            results['before_posts'] = call('channel_history', channel_id=channel)['messages']
            require(not results['before_posts'], 'Expected empty channel')
            if not bootstrap:
                exercise(surface, call, channel, session, results, png_preview)
            surface.key('ctrl+b')
            surface.key('d')
            require(surface.terminal.wait(timeout=20) == 0, 'TUI failed to detach')
            provider.stop('pi', 'Verified fixture attachments.')
        results['passed'] = True
    finally:
        results['cleanup'] = owned.close()['survivors']
        write_json(evidence / 'result.json', results)


def pasted_preview(ui):
    """Require the source's blue/gold quadrant pattern on the actual history framebuffer."""
    path = ui.owned.evidence / 'png-preview.png'
    colors = ((76, 177, 228), (243, 200, 101))
    def observe():
        ui.owned.command([ui.tools['import'], '-window', ui.window, path])
        with Image.open(path) as frame:
            image = frame.convert('RGB').crop((frame.width // 2, 0, frame.width, 3 * frame.height // 4))
        masks = []
        for color in colors:
            r, g, b = ImageChops.difference(image, Image.new('RGB', image.size, color)).split()
            masks.append(ImageChops.lighter(r, ImageChops.lighter(g, b)).point(lambda d: 255 if d <= 5 else 0))
        bbox = ImageChops.lighter(*masks).getbbox()
        if not bbox:
            return None
        x, y, right, bottom = bbox
        width, height = right - x, bottom - y
        if width < 8 or height < 8:
            return None
        for i, j, color in ((1, 1, 0), (3, 1, 1), (1, 3, 1), (3, 3, 0)):
            if not masks[color].getpixel((x + width * i // 4, y + height * j // 4)):
                return None
        return {'size_px': [width, height], 'color_pixels': [m.histogram()[255] for m in masks]}
    with Changes([ui.output]) as changes:
        return changes.until(observe, 'Actual pasted PNG quadrant pattern', timeout=25)


def exercise(ui, call, channel, session, results, png_preview):
    groups = artifacts()
    pdf, opaque = groups['sender']
    png, text = groups['receiver']
    files = [ui.root / name for name in ('report with spaces.pdf', 'opaque.bin', '東京 café.txt')]
    for path, item in zip(files, (pdf, opaque, text), strict=True):
        path.write_bytes(item.data)
    artifact_root = session.state / 'channel-artifacts'
    require(artifact_root.is_dir() and not any(artifact_root.iterdir()), 'Expected empty artifact store')
    ui.paste('image/png', png.data, 'png')
    ui.screen(lambda t: 'clipboard.png' in t, 'PNG staged, not sent')
    ui.capture('png-draft')
    require(not call('channel_history', channel_id=channel)['messages'], 'Paste created a post')
    require(not any(artifact_root.iterdir()), 'Paste uploaded or published before Send')
    ui.clipboard('text/plain', b'clipboard changed before Send', 'replaced-png')
    ui.key('Return')
    ui.screen(lambda t: '1/1 ·' not in t and 'You' in t, 'Posted PNG in history, composer cleared')
    ui.capture('png-post')
    def read_post(count, expected):
        history = call('channel_history', channel_id=channel)['messages']
        require(len(history) == count, 'Unexpected post count')
        rows = [x.get('message', x) for x in history]
        post = max(rows, key=lambda x: x['sequence'])
        page = call('channel_read', channel_id=channel, message_id=post['id'])
        require(page['text'] == '' and page['message']['author']['kind'] == 'user', 'Expected file-only user post')
        require(len(page['attachments']) == len(expected), 'Unexpected file count')
        for (name, artifact), desc in zip(expected, page['attachments'], strict=True):
            require(desc['file']['display_name'] == name and desc['file']['sha256'] == artifact.sha256, 'Wrong descriptor')
            dest = ui.root / f"fetched-{desc['id']}"
            require(not dest.exists(), 'Destination unexpectedly exists before fetch')
            call('channel_fetch', channel_id=channel, attachment_id=desc['id'], path=str(dest))
            require(dest.read_bytes() == artifact.data, 'Authenticated agent fetch returned different bytes')
        return post['id']
    results['png_post'] = read_post(1, [('clipboard.png', png)])
    if png_preview:
        results['pasted_preview'] = pasted_preview(ui)
        return
    ui.key('alt+a')
    ui.screen(lambda t: 'Attach local file' in t, 'Explicit Attach opened')
    ui.rc('send-text', '--', str(files[1]))
    ui.screen(lambda t: str(files[1]) in t, 'Literal client path painted before confirmation')
    ui.key('Return')
    ui.screen(lambda t: files[1].name in t and 'Attach local file' not in t, 'Client path staged')
    files[1].write_bytes(b'changed-source')
    ui.key('Return')
    ui.screen(lambda t: 'reselect' in t.lower(), 'Source change blocked Send')
    require(len(call('channel_history', channel_id=channel)['messages']) == 1, 'Changed source created a post')
    ui.key('alt+Down')
    ui.key('alt+Delete')
    ui.screen(lambda t: files[1].name not in t, 'Changed selection removed')
    files[1].write_bytes(opaque.data)
    ui.paste('text/uri-list', ('\r\n'.join(p.as_uri() for p in files) + '\r\n').encode(), 'uris')
    ui.screen(lambda t: all(p.name in t for p in files), 'All explicit file URIs staged')
    ui.capture('multi-draft')
    # Hold only the verified fixture daemon, so Cancel reaches the client before
    # the server can acknowledge a single byte. No throughput/timing assumption.
    daemon = session.host.process
    require(daemon.poll() is None and daemon.pid == session.host.identity['pid'], 'Wrong fixture daemon')
    daemon.send_signal(signal.SIGSTOP)
    try:
        ui.key('Return')
        ui.screen(lambda t: 'Uploading files' in t, 'Upload pending; client still responsive')
        ui.key('alt+x')
        ui.screen(lambda t: 'Canceling upload' in t or 'Upload canceled' in t, 'Cancel acknowledged by client')
    finally:
        daemon.send_signal(signal.SIGCONT)
    ui.screen(lambda t: 'Upload canceled' in t and all(p.name in t for p in files), 'Canceled draft retained')
    require(len(call('channel_history', channel_id=channel)['messages']) == 1, 'Canceled upload created a post')
    ui.capture('canceled-draft')
    ui.key('Return')
    ui.screen(lambda t: '1/3 ·' not in t and files[2].name in t, 'Posted multiple files, composer cleared')
    results['files_post'] = read_post(2, list(zip((p.name for p in files), (pdf, opaque, text), strict=True)))
    binary = replace(opaque, data=opaque.data * 2048)
    ui.paste('application/octet-stream', binary.data, 'binary')
    ui.screen(lambda t: 'clipboard.bin' in t and '1/1 ·' in t, 'Opaque clipboard bytes staged')
    ui.key('Return')
    ui.screen(lambda t: '1/1 ·' not in t and 'clipboard.bin' in t, 'Opaque file posted')
    results['binary_post'] = read_post(3, [('clipboard.bin', binary)])
    ui.paste('text/plain', str(files[1]).encode(), 'literal')
    ui.screen(lambda t: str(files[1]) in t, 'Ordinary path remains literal composer text')
    ui.capture('literal-path')
    require(len(call('channel_history', channel_id=channel)['messages']) == 3, 'Ordinary paste created a post')
    results['device'] = {'offer_packets': ui.input.read_bytes().count(b'5522;type=read'),
                         'read_requests': ui.output.read_bytes().count(b'5522;type=read')}
    require(all(results['device'].values()), 'No actual Kitty MIME offer/read on wire')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--pair', type=Path, required=True)
    parser.add_argument('--evidence', type=Path, required=True)
    parser.add_argument('--xclip', type=Path, default=Path('xclip'), help='Native X11 clipboard owner (default: showcase xclip)')
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--bootstrap', action='store_true', help='Verify private sessions, devices and readers without staging')
    mode.add_argument('--png-preview', action='store_true', help='Verify the pasted PNG and its inline pixels on a card-enabled build')
    parser.add_argument('--namespace-root', type=Path)
    parser.add_argument('--inside', action='store_true')
    args = parser.parse_args()
    evidence = args.evidence.resolve()
    switches = ['--evidence', str(evidence), '--pair', str(evidence / 'pair'), '--xclip', str(native(args.xclip))]
    if args.bootstrap:
        switches.append('--bootstrap')
    elif args.png_preview:
        switches.append('--png-preview')
    if args.namespace_root:
        enter_namespace(args.namespace_root, [(evidence, True)], [str(Path(__file__).resolve()), '--inside', *switches])
    if args.inside:
        require({n for _, n in socket.if_nameindex()} == {'lo'}, 'Fixture is not offline')
        drop_namespace_capabilities()
        for route in ('local', 'ssh'):
            with tempfile.TemporaryDirectory(prefix='bc-') as tmp:
                scenario(Path(tmp), evidence / route, args.pair, route, args.bootstrap, args.xclip, args.png_preview)
        return
    evidence.mkdir(parents=True, mode=0o700, exist_ok=False)
    for name in ('pair', 'controller'):
        (evidence / name).mkdir(mode=0o700)
    for name in ('bkpr', 'bkprd'):
        path = native(args.pair / name)
        frozen = evidence / 'pair' / name
        shutil.copyfile(path, frozen)
        frozen.chmod(0o500)
        require(digest(path) == digest(frozen), 'Executable changed during fixture setup')
    for name in ('composer.py', 'attachments.py', 'provider.py', 'capture.py', 'runtime.py', 'frame.py'):
        shutil.copyfile(Path(__file__).with_name(name), evidence / 'controller' / name)
    supervise_namespace(evidence, evidence / 'controller' / 'composer.py', switches)


if __name__ == '__main__':
    main()
