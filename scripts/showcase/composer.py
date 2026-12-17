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
import time
import uuid

from PIL import Image, ImageChops

sys.dont_write_bytecode = True
from attachments import BLUE, GOLD, artifacts, drop_namespace_capabilities, require
from capture import Host, Session, native_process, spawn_spec, start_ssh
from provider import ScriptedProvider, native_harness, prepare_pi_profile
from runtime import (Changes, OwnedProcesses, digest, enter_namespace, native, private_environment,
                     start_display, supervise_namespace, wait_path, write_json)


MANAGED_MARKER = '.bkpr-managed-artifacts-v1'


class Surface:
    def __init__(self, owned, tools, root, client, *, kitty_overrides=None):
        self.owned, self.tools, self.root = owned, tools, root
        self.listen, self.output, self.input = (root / name for name in ('kitty', 'terminal.out', 'terminal.in'))
        options = dict(allow_remote_control='socket-only', confirm_os_window_close='0', remember_window_size='no',
                       hide_window_decorations='yes', window_padding_width='0', initial_window_width='140c',
                       initial_window_height='44c', font_family=owned.env.get('SHOWCASE_FONT', 'monospace'))
        options.update(kitty_overrides or {})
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

    def click(self, label, modifiers=()):
        text = self.screen(lambda s: label in s, label)
        row, line = next((i, line) for i, line in enumerate(text.splitlines()) if label in line)
        grid = json.loads(self.rc('ls'))[0]['tabs'][0]['windows'][0]
        bounds = dict(line.split('=', 1) for line in self.owned.command([self.tools['xdotool'], 'getwindowgeometry',
                      '--shell', self.window]).stdout.decode().splitlines() if '=' in line)
        x = int((line.index(label) + 1.5) * int(bounds['WIDTH']) / grid['columns'])
        y = int((row + .5) * int(bounds['HEIGHT']) / grid['lines'])
        if modifiers:
            self.owned.command([self.tools['xdotool'], 'keydown', *modifiers])
        try:
            self.owned.command([self.tools['xdotool'], 'mousemove', '--window', self.window, x, y, 'click', '1'])
        finally:
            if modifiers:
                self.owned.command([self.tools['xdotool'], 'keyup', *modifiers])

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

    def capture(self, label, text=None):
        self.owned.command([self.tools['import'], '-window', self.window, self.owned.evidence / f'{label}.png'])
        (self.owned.evidence / f'{label}.txt').write_text(
            self.rc('get-text', '--extent', 'screen') if text is None else text, encoding='utf-8')


def file_view(root, pair, *directories):
    allowed = [Path(p) for p in ('/nix', '/etc', '/proc', '/dev', '/bin', '/usr', '/lib', '/lib64',
                                '/run/current-system')]
    allowed = [p for p in allowed if p.exists()]
    allowed += [*directories, root / 'ssh', root / 'bin', pair]
    return [native('setpriv'), '--no-new-privs', '--landlock-access', 'fs:read-file,refer',
            *(f'--landlock-rule=path-beneath:read-file:{p}' for p in allowed),
            *(f'--landlock-rule=path-beneath:refer:{p}' for p in directories), '--']


def check_source_views(ui, provider, files, items):
    checksum = ui.tools['sha256sum']
    client = ui.owned.command([checksum, '--', *files]).stdout.decode().splitlines()
    require(client == [f'{item.sha256}  {path}' for path, item in zip(files, items, strict=True)],
            'Client cannot read the exact attachment source bytes')
    denial_probe = """import errno
import sys

for path in sys.argv[1:]:
    try:
        with open(path, 'rb'):
            raise SystemExit(f'SSH-side process can open client source: {path}')
    except PermissionError as error:
        if error.errno != errno.EACCES:
            raise
    print(path)
"""
    provider.pi_bash(shlex.join([sys.executable, '-c', denial_probe, *map(str, files)]))
    denied = provider.wait_result('pi', 'bash', timeout=30)
    require(isinstance(denied, str) and denied.splitlines() == list(map(str, files)),
            f'SSH-side Pi did not report EACCES for every client source: {denied}')
    return {'client_sha256': client, 'server_open_eacces': denied.splitlines()}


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
    completed = False
    try:
        with ExitStack() as exits:
            provider = ScriptedProvider(root / 'fake-model')
            exits.callback(provider.close)
            prepare_pi_profile(Path(host_env['HOME']), {'reader': provider.base_url}, default='reader')
            client = [pair / 'bkpr']
            prefix = ()
            host_root = root
            if route == 'ssh':
                work = dirs['server'] / 'tmp'
                work.mkdir(mode=0o700)
                host_env['TMPDIR'] = str(work)
                prefix = file_view(root, pair, dirs['server'])
                config, helper, facts = start_ssh(owned, tools, root, host_env, pair, launch_prefix=prefix)
                results['ssh'] = facts
                client += ['-s', 'forgebox:composer', '--ssh-config', config, '--remote-bkpr-bin', helper]
                host_root = dirs['server']
            host = Host('files', host_env, pair, owned, host_root, launch_prefix=prefix)
            session = Session('composer', host, host_root)
            session.start()
            exits.callback(host.stop)
            exits.callback(session.stop)
            if route == 'local':
                client += ['-s', 'composer', '--bkprd', pair / 'bkprd']
            spec = spawn_spec([pair / 'bkpr', 'run', 'pi', '--model', 'reader/pi', '--thinking', 'off', '--', 'Inspect the fixture channel.'], host_root, host_env, 'Fixture reader')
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
                exercise(surface, call, channel, session, provider, results, png_preview)
            surface.key('ctrl+b')
            surface.key('d')
            require(surface.terminal.wait(timeout=20) == 0, 'TUI failed to detach')
            provider.stop('pi', 'Verified fixture attachments.')
        completed = True
    finally:
        results['cleanup'] = owned.close()['survivors']
        results['passed'] = completed
        write_json(evidence / 'result.json', results)


def png_quadrants(path, *, rows=None):
    with Image.open(path) as frame, frame.convert('RGB') as rgb:
        top, bottom = (0, 3 * frame.height // 4) if rows is None else (
            rows[0] * frame.height // rows[2], rows[1] * frame.height // rows[2])
        image = rgb.crop((frame.width // 2, top, frame.width, bottom))
    masks = []
    for color in (BLUE, GOLD):
        r, g, b = ImageChops.difference(image, Image.new('RGB', image.size, color)).split()
        masks.append(ImageChops.lighter(r, ImageChops.lighter(g, b)).point(lambda d: 255 if d == 0 else 0))
    if not (bbox := ImageChops.lighter(*masks).getbbox()):
        return None
    x, y, right, bottom = bbox
    width, height = right - x, bottom - y
    if width < 8 or height < 8:
        return None
    for i, j, color in ((1, 1, 0), (3, 1, 1), (1, 3, 1), (3, 3, 0)):
        if not masks[color].getpixel((x + width * i // 4, y + height * j // 4)):
            return None
    return {'size_px': [width, height], 'color_pixels': [m.histogram()[255] for m in masks]}


def pasted_preview(ui, content, *, rows=None):
    target = ui.owned.evidence / 'png-preview.png'
    # The physical compositor may finish after the final VT write.
    with tempfile.TemporaryDirectory(dir=target.parent) as samples:
        candidate = Path(samples) / target.name
        deadline = time.monotonic() + 15
        while (remaining := deadline - time.monotonic()) > 0:
            require(ui.terminal.poll() is None, 'Kitty exited before the PNG preview was visible')
            ui.owned.command([ui.tools['import'], '-window', ui.window, candidate], timeout=remaining)
            if (proof := png_quadrants(candidate, rows=rows)) and time.monotonic() < deadline:
                candidate.rename(target)
                break
            time.sleep(min(0.1, max(0.0, deadline - time.monotonic())))
        else:
            raise RuntimeError('Actual pasted PNG did not present all four checkerboard quadrants')
    (target.parent / 'png-preview.txt').write_text(content, encoding='utf-8')
    return {**proof, 'frame_sha256': digest(target)}


def artifact_stamp(path):
    stat = path.stat()
    return {'device': stat.st_dev, 'inode': stat.st_ino, 'size': stat.st_size,
            'mtime_ns': stat.st_mtime_ns, 'ctime_ns': stat.st_ctime_ns, 'sha256': digest(path)}


def artifact_inventory(root):
    return {path.name: artifact_stamp(path) for path in sorted(root.iterdir())}


def exercise(ui, call, channel, session, provider, results, png_preview):
    groups = artifacts()
    pdf, opaque = groups['sender']
    png, text = groups['receiver']
    artifact_root = session.state / 'channel-artifacts'
    inventory = artifact_inventory(artifact_root)
    require(set(inventory) == {MANAGED_MARKER}, 'Expected a fresh managed store with only its marker')

    def history():
        return call('channel_history', channel_id=channel)['messages']

    def read_post(count, expected, body):
        rows = history()
        require(len(rows) == count, 'Unexpected post count')
        post = max(rows, key=lambda row: row['sequence'])
        page = call('channel_read', channel_id=channel, message_id=post['id'])
        require(page['text'] == body and page['message']['author']['kind'] == 'user',
                f'Expected exact user post {body!r}, got {page["text"]!r}')
        require(len(page['attachments']) == len(expected), 'Unexpected file count')
        labels = [f'[{"Image" if artifact.mime.startswith("image/") else "File"} {slot}]'
                  for slot, (_, artifact) in enumerate(expected, 1)]
        require(page.get('attachment_labels', []) == labels, 'Wrong numbered attachment labels')
        spans = []
        for label, desc in zip(labels, page['attachments'], strict=True):
            start = body.encode().index(label.encode())
            spans.append({'start': start, 'end': start + len(label.encode()), 'attachment_id': desc['id']})
        require(page.get('attachment_spans', []) == spans, 'Wrong durable attachment positions')
        for (name, artifact), desc in zip(expected, page['attachments'], strict=True):
            file = desc['file']
            require(file['display_name'] == name and file['sha256'] == artifact.sha256, 'Wrong descriptor')
            stored = Path(file['host_path'])
            require(stored.parent == artifact_root and digest(stored) == artifact.sha256, 'Wrong managed bytes')
            dest = session.root / f"fetched-{desc['id']}"
            require(not dest.exists(), 'Destination unexpectedly exists before fetch')
            call('channel_fetch', channel_id=channel, attachment_id=desc['id'], path=str(dest))
            require(dest.read_bytes() == artifact.data, 'Authenticated agent fetch returned different bytes')
        return page

    ui.paste('image/png', png.data, 'png')
    ui.screen(lambda t: 'clipboard.png' in t and '1/1 ·' in t, 'PNG staged, not sent')
    ui.capture('png-draft')
    require(not history(), 'Paste created a post')
    pasted_inventory = artifact_inventory(artifact_root)
    require(pasted_inventory == inventory, 'Paste changed the managed artifact inventory before Send')
    results['before_send_inventory'] = {'before_paste': inventory, 'after_paste': pasted_inventory}
    ui.clipboard('text/plain', b'clipboard changed before Send', 'replaced-png')
    ui.key('Return')
    content = ui.screen(lambda t: '1/1 ·' not in t and 'You' in t and 'clipboard.png' in t,
                        'Posted PNG in history, composer cleared')
    results['png_post'] = read_post(1, [('clipboard.png', png)], '[Image 1]')['message']['id']
    if png_preview:
        results['pasted_preview'] = pasted_preview(ui, content)
        return
    ui.capture('png-post', content)
    after_png = history()
    persisted_before_files = artifact_inventory(artifact_root)

    sources = ui.root / 'client' / 'files'
    sources.mkdir(mode=0o700)
    items = (pdf, opaque, text)
    files = [sources / name for name in ('report with spaces.pdf', 'opaque.bin', '東京 café.txt')]
    for path, item in zip(files, items, strict=True):
        path.write_bytes(item.data)
    if results['route'] == 'ssh':
        results['source_views'] = check_source_views(ui, provider, files, items)

    first, blocked, last = files[0], files[2], files[1]

    def all_staged(t):
        return all(any(f'{index}/3 ·' in line and path.name in line for line in t.splitlines())
                   for index, path in enumerate((first, blocked, last), 1))

    confirmation = 'Attach these paths from this computer?'
    uris = '\r\n'.join(path.as_uri() for path in (first, blocked, last))
    ui.paste('text/uri-list', f'{uris}\r\n'.encode(), 'uris')
    results['uri_confirmation_required'] = False
    found = ui.screen(lambda t: confirmation in t or all_staged(t), 'Client file-list confirmation or staged files')
    if confirmation in found:
        ui.capture('file-list-confirmation', found)
        expected = [confirmation, '3 offered files', *map(str, (first, blocked, last))]
        rows = [line for line in found.splitlines() if any(part in line for part in expected)]
        require(len(rows) == len(expected) and all(part in row for part, row in zip(expected, rows)),
                f'File-list confirmation did not list the exact fixture paths in order: {rows}')
        results['uri_confirmation_required'] = True
        require(history() == after_png and artifact_inventory(artifact_root) == persisted_before_files,
                'Unconfirmed URI list created a post or changed managed files')
        ui.key('y')
    ui.screen(all_staged, 'All explicit file URIs staged in paste order')
    require(history() == after_png and artifact_inventory(artifact_root) == persisted_before_files,
            'URI paste created a post or changed managed files before Send')
    ui.capture('multi-draft')

    # Hold the verified fixture daemon until the client accepts Cancel.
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
    ui.screen(lambda t: 'Upload canceled' in t and all_staged(t), 'Canceled draft retained')
    require(history() == after_png, 'Canceled upload created a post')
    ui.capture('canceled-draft')

    # Only the first item can finalize; the invalid second item must block the whole post.
    blocked.write_bytes(b'changed-source')
    ui.key('Return')
    ui.screen(lambda t: all_staged(t) and any(
        blocked.name in line and any(hint in line.lower() for hint in ('reselect', 'source changed', 'attach again'))
        for line in t.splitlines()), 'Later changed selection rejected, entire draft retained')
    require(history() == after_png, 'A partial upload created a subset post')
    persisted_partial = artifact_inventory(artifact_root)
    extra = persisted_partial.keys() - persisted_before_files.keys()
    require(len(extra) == 1 and all(persisted_partial.get(name) == stamp
                                    for name, stamp in persisted_before_files.items()),
            'Partial upload did not persist just the first file')
    completed = artifact_root / extra.pop()
    require(completed.suffix == '.pdf' and persisted_partial[completed.name]['sha256'] == pdf.sha256,
            'Partial upload did not finalize the expected PDF')
    ui.capture('partial-failure')

    ui.key('alt+Down')
    ui.key('alt+Down')
    ui.key('alt+Delete')
    ui.screen(lambda t: '1/2 ·' in t and blocked.name not in t, 'Changed selection removed, other files kept')
    blocked.write_bytes(text.data)
    ui.key('alt+a')
    ui.screen(lambda t: 'Attach local file' in t, 'Explicit Attach opened')
    ui.rc('send-text', '--', str(blocked))
    ui.screen(lambda t: str(blocked) in t and 'Attach local file' in t, 'Client path painted before confirmation')
    ui.key('Return')
    ui.screen(lambda t: any('3/3 ·' in line and blocked.name in line for line in t.splitlines())
              and 'Attach local file' not in t, 'Fresh client selection staged after retained files')
    ui.key('Return')
    ui.screen(lambda t: '1/3 ·' not in t and blocked.name in t, 'Posted all files, composer cleared')
    files_post = read_post(2, list(zip((p.name for p in files), items, strict=True)),
                           '[File 1]  [File 2][File 3]')
    first_desc = files_post['attachments'][0]
    final_inventory = artifact_inventory(artifact_root)
    remaining = {Path(desc['file']['host_path']).name for desc in files_post['attachments'][1:]}
    require(first_desc['id'] == completed.stem and Path(first_desc['file']['host_path']) == completed
            and final_inventory.get(completed.name) == persisted_partial[completed.name]
            and final_inventory.keys() == persisted_partial.keys() | remaining,
            'Retry did not reuse the already finalized artifact unchanged')
    results['files_post'] = files_post['message']['id']
    results['files_verified'] = [{'id': desc['id'], 'name': desc['file']['display_name'],
                                  'sha256': desc['file']['sha256']} for desc in files_post['attachments']]
    results['partial_upload_recovery'] = {
        'history_before_retry': [row['id'] for row in after_png],
        'first_finalized_id': completed.stem, 'first_posted_id': first_desc['id'],
        'unchanged_first_artifact': persisted_partial[completed.name],
    }

    binary = replace(opaque, data=opaque.data * 2048)
    ui.clipboard('application/octet-stream', binary.data, 'binary')
    signaled = time.monotonic_ns()
    ui.key('ctrl+shift+v')
    ui.screen(lambda t: 'clipboard.bin' in t and '1/1 ·' in t, 'Opaque clipboard bytes staged')
    staged = time.monotonic_ns()
    before_send_bytes = ui.output.stat().st_size
    send = time.monotonic_ns()
    ui.key('Return')
    ui.screen(lambda t: '1/1 ·' not in t and 'clipboard.bin' in t, 'Opaque file posted')
    visible = time.monotonic_ns()
    visible_bytes = ui.output.stat().st_size
    binary_post = read_post(3, [('clipboard.bin', binary)], '[File 1]')['message']
    results['binary_post'] = binary_post['id']
    results['binary_workload'] = {
        'clipboard_bytes': len(binary.data), 'paste_signal_to_staging_ms': (staged - signaled) / 1e6,
        'send_to_history_visible_ms': (visible - send) / 1e6, 'committed_unix_ms': binary_post['posted_at_ms'],
        'terminal_output_bytes_during_send': visible_bytes - before_send_bytes,
    }

    literal = str(files[1])

    def literal_draft(t):
        for line in t.splitlines():
            text = line.partition('〉 ')[2].split()
            if len(text) >= 5 and text[-3] == 'Attach' and text[-1] == 'Send' and text[:-4] == [literal]:
                return True
        return False

    marker = f'peer-live-{uuid.uuid4().hex[:12]}'
    literal_inventory = artifact_inventory(artifact_root)
    ui.paste('text/plain', literal.encode(), 'literal')
    ui.screen(lambda t: literal_draft(t) and marker not in t, 'Ordinary path remains exact literal composer text')
    after_binary = history()
    require(len(after_binary) == 3, 'Ordinary paste created a post')
    peer = call('channel_post', channel_id=channel, text=marker, idempotency_key=marker)['message']
    require(peer['author']['kind'] == 'agent' and not peer['attachments'], 'Expected native peer text post')
    final = ui.screen(lambda t: any(line.rstrip().endswith(marker) for line in t.splitlines())
                      and literal_draft(t) and 'Channel catalog stopped' not in t,
                      'Fresh native peer post visible in Kitty with the exact literal draft preserved')
    ui.capture('literal-path', final)
    after_peer = history()
    expected_ids = {row['id'] for row in after_binary} | {peer['id']}
    require(len(after_peer) == 4 and {row['id'] for row in after_peer} == expected_ids,
            'History did not gain exactly the authenticated peer post')
    peer_page = call('channel_read', channel_id=channel, message_id=peer['id'])
    require(peer_page['message'] == peer and peer_page['text'] == marker, 'Peer did not post the exact marker')
    ui.key('Return')
    ui.screen(lambda t: not literal_draft(t) and any(line.rstrip().endswith(literal)
                                                    for line in t.splitlines()),
              'Former literal draft is now visible in the transcript')
    literal_post = read_post(5, [], literal)['message']
    require(artifact_inventory(artifact_root) == literal_inventory, 'Literal draft changed stored artifacts')
    results['live_literal_draft'] = {'path': literal, 'peer_marker': marker, 'peer_message_id': peer['id'],
                                     'literal_post_id': literal_post['id']}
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
