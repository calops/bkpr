"""Verify passive usage capture, SSH subscription and the shared native mobile card.

Requires matching native executables with the usage capture helper and the foreground
lab. Run in the same loopback-only, same-UID namespace as the existing push fixture.
No real provider, credentials, live session or persisted profile is used.
"""

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import uuid

sys.dont_write_bytecode = True
REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / 'gui/transport-smoke'))
from run import SIZE, freeze, private_env, require, wait_for
from push import private_network
from push_host import Host
from runtime import OwnedProcesses, native
from watch import NativeWindow

ACTOR = r'''
import json
import os
from pathlib import Path
import subprocess
import sys

home = Path.home()
config = json.loads(Path(os.environ['BKPR_INTEGRATION_FILE']).read_text())
grant = config['grant']
env = {**os.environ, 'BKPR_CAPTURE_LAUNCH_ID': grant['launch_id'],
       'BKPR_CAPTURE_TOKEN': grant['token'], 'BKPR_CAPTURE_HARNESS': 'omp',
       'BKPR_CAPTURE_PROGRAM': config['program'], 'BKPR_SOCKET': config['socket'],
       'BKPR_PANE_ID': grant['pane_id']}

def capture(*args, report=None):
    child = subprocess.run([config['program'], 'capture', *args], env=env,
        input=None if report is None else json.dumps(report).encode(), capture_output=True, timeout=10)
    if child.returncode:
        raise RuntimeError(child.stderr.decode(errors='replace').replace(grant['token'], '[REDACTED]'))
    return child.stdout

try:
    capture('bind', '--source', 'omp_extension', '--session-id', 'mobile-usage-fixture')
    capture('usage', '--stdin', report=json.loads(Path(sys.argv[2]).read_text()))
    (home / 'ready').write_text(grant['launch_id'])
    with os.fdopen(os.open(sys.argv[1], os.O_RDWR), 'r') as commands:
        for line in commands:
            request = json.loads(line)
            if request['kind'] == 'exit':
                break
            capture('usage', '--stdin', report=request['report'])
            (home / 'updated').write_text(str(request['report']['sequence']))
except Exception as error:
    (home / 'failed').write_text(str(error))
    raise
'''


def report(sequence, fraction):
    return {'sequence': sequence, 'accounts': [{
        'account': {'provider_id': 'fixture-provider', 'provider_name': 'Fixture Provider',
                    'account_id': 'private-single-account', 'account_label': 'hidden@example.test'},
        'observed_at_ms': 1796896800000,
        'observation': {'state': 'available', 'source_at_ms': None, 'windows': [
            {'id': 'five-hour', 'label': 'Five hour', 'unit': {'kind': 'fraction'},
             'used': fraction, 'remaining': None, 'limit': None,
             'resets_at_ms': 1796904000000, 'duration_seconds': 18000,
             'notes': ['Applies only to coding models', 'Models: code-large and code-small'],
             'limited': False},
            {'id': 'weekly', 'label': 'Weekly', 'unit': {'kind': 'tokens'},
             'used': 12000.0, 'remaining': None, 'limit': 50000.0,
             'resets_at_ms': 1796983200000, 'duration_seconds': 604800,
             'notes': ['Combined across model families'], 'limited': None},
            {'id': 'overage', 'label': 'Overage', 'unit': {'kind': 'credits'},
             'used': 2.0, 'remaining': -2.0, 'limit': 0.0,
             'resets_at_ms': None, 'duration_seconds': None, 'notes': [], 'limited': True},
        ]},
    }], 'active': [{'provider_id': 'fixture-provider', 'account_id': 'private-single-account'}]}


def version_report():
    return {'sequence': 1, 'accounts': [], 'active': [], 'version_requirement': {
        'actual_version': None, 'minimum_version': '99.0.0'}}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--pair', type=Path, required=True)
    parser.add_argument('--client', type=Path, required=True)
    parser.add_argument('--out', type=Path, required=True)
    args = parser.parse_args()
    args.out.mkdir(mode=0o700, parents=True, exist_ok=False)
    proof = {'network': private_network()}
    with tempfile.TemporaryDirectory(prefix='bku.', dir='/tmp') as directory:
        root = Path(directory)
        host_root = root / 'h'
        host_root.mkdir(mode=0o700)
        owned = OwnedProcesses(private_env(host_root / 'e'), root)
        host = None
        try:
            ca = host_root / 'ca.pem'
            owned.command([native('openssl'), 'req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1',
                '-subj', '/CN=Bkpr private usage fixture', '-keyout', host_root / 'ca.key', '-out', ca])
            host = Host(args.pair, owned, host_root, ca, proof)
            client_key = root / 'client'
            owned.command([native('ssh-keygen'), '-q', '-t', 'ed25519', '-N', '', '-f', client_key])
            config, pin = host.prepare_ssh(client_key.with_suffix('.pub').read_bytes().strip())
            host.start_ssh('sshd')
            key = owned.command([native('ssh-keygen'), '-lf', client_key.with_suffix('.pub'), '-E', 'sha256']).stdout.decode().split()[1]
            profile = root / 'profile.json'
            profile.write_text(json.dumps({'version': 2, 'profiles': [{'id': uuid.uuid4().hex, 'revision': 1,
                'profile': {'address': config['address'], 'username': config['username'], 'binary': str(host.bkpr), 'pin_line': pin},
                'preferences': {'credential': key, 'enabled': True, 'sessions': [host.session['session_id']]}}]}))
            profile.chmod(0o600)
            home = host_root / 'omp-home'
            home.mkdir(mode=0o700)
            fifo = host_root / 'omp-commands'
            os.mkfifo(fifo, 0o600)
            seed = host_root / 'usage.json'
            seed.write_text(json.dumps(version_report()))
            actor = host_root / 'omp-actor.py'
            actor.write_text(ACTOR)
            runner = freeze(native('sh'), host_root / 'omp')
            wrapper = host_root / 'bin/omp'
            wrapper.write_text(f'#!{runner}\n"{native(sys.executable)}" -I -S "{actor}" "{fifo}" "{seed}"\n')
            wrapper.chmod(0o500)
            registry = host.request(host.session_endpoint, 'inspect')['registry']
            workspace, = registry['workspaces']
            opened = host.request(host.session_endpoint, 'window_create', workspace_id=workspace['id'],
                expected_revision=workspace['revision'], name='Usage fixture', spec={
                    'argv': [str(host.bkpr), 'run', 'omp'], 'cwd': str(home), 'home': str(home),
                    'isolated_environment': True, 'size': SIZE, 'title': 'Usage fixture'})

            def ready():
                require(not (home / 'failed').exists(), (home / 'failed').read_text() if (home / 'failed').exists() else '')
                return (home / 'ready').is_file()

            wait_for(ready, 'launch-authenticated usage observation')
            original = host.request(host.session_endpoint, 'usage', after=None, wait_ms=0)
            proof['initial_snapshot'] = original
            source = next(source for source in original['sources'] if source['launch_id'] == (home / 'ready').read_text())
            require(source['live'] and not source['report']['accounts']
                    and source['report']['version_requirement']['actual_version'] is None,
                    'Backend lost a zero-account native version requirement')
            tools = {name: native(name) for name in ('Xvfb', 'xdotool', 'xwininfo', 'magick', 'tesseract')}
            client_env = private_env(root / 'c')
            window = NativeWindow(owned, tools, client_env, args.out, SIZE)
            client = freeze(args.client, root / 'client-ui')
            with (root / 'client.log').open('wb') as log:
                ui = subprocess.Popen([client, '--profile', profile, '--private-key', client_key], env=client_env,
                    stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
            owned.children.append(('client', ui))
            identifier = window.find(ui, time.monotonic() + 30)
            window.command('xdotool', 'windowfocus', '--sync', identifier, deadline=time.monotonic() + 10)
            window.click_label(ui, identifier, 'push-source', 'home-ready', time.monotonic() + 30)
            window.click_label(ui, identifier, 'Provider usage', 'usage-disclosure', time.monotonic() + 30)
            proof['unsupported'] = window.observe_label(ui, identifier, 'Usage requires Omp 99.0.0 or later',
                'unsupported-native-version', time.monotonic() + 30,
                present=('Reported version: unknown',), absent=('hidden@example.test', '0% used'))
            with fifo.open('w') as stream:
                stream.write(json.dumps({'kind': 'update', 'report': report(2, 0.34)}) + '\n')
            wait_for(lambda: (home / 'updated').is_file() or (home / 'failed').exists(),
                     'supported usage observation receipt')
            ready()
            supported = host.request(host.session_endpoint, 'usage', after=None, wait_ms=0)
            current = next(candidate for candidate in supported['sources'] if candidate['launch_id'] == source['launch_id'])
            require(len(current['report']['accounts'][0]['observation']['windows']) == 3,
                    'Backend lost an independently reported window')
            proof['live'] = window.observe_label(ui, identifier, '34% used', 'live-usage', time.monotonic() + 30,
                present=('Fixture Provider', 'Five hour', 'Weekly', 'Not limited',
                         'Applies only to coding models', 'code-large and code-small'),
                absent=('hidden@example.test', 'Usage requires'))
            with fifo.open('w') as stream:
                stream.write(json.dumps({'kind': 'update', 'report': report(3, 0.61)}) + '\n')
            wait_for(lambda: ((home / 'updated').is_file() and (home / 'updated').read_text() == '3')
                     or (home / 'failed').exists(), 'native usage update receipt')
            ready()
            proof['updated'] = window.observe_label(ui, identifier, '61% used', 'updated-usage', time.monotonic() + 30,
                absent=('34% used', 'hidden@example.test'))
            countdown = report(4, 0.61)
            countdown['accounts'][0]['observation']['windows'][0]['resets_at_ms'] = int(time.time() * 1000) + 4000
            with fifo.open('w') as stream:
                stream.write(json.dumps({'kind': 'update', 'report': countdown}) + '\n')
            wait_for(lambda: ((home / 'updated').is_file() and (home / 'updated').read_text() == '4')
                     or (home / 'failed').exists(), 'countdown observation receipt')
            ready()
            proof['countdown_pending'] = window.click_label(ui, identifier, 'Resets in', 'pending-reset',
                time.monotonic() + 10, below=('Five hour', 140), observe_only=True)
            proof['countdown_due'] = window.click_label(ui, identifier, 'Reset due', 'due-reset',
                time.monotonic() + 10, below=('Five hour', 140), observe_only=True, present=('61% used',))
            unchanged = host.request(host.session_endpoint, 'usage', after=None, wait_ms=0)
            retained = next(candidate for candidate in unchanged['sources'] if candidate['launch_id'] == source['launch_id'])
            require(retained['report']['sequence'] == 4
                    and retained['report']['accounts'][0]['observation']['windows'][0]['used'] == 0.61,
                    'Passing a reset deadline must not refill the native observation')
            window.command('xdotool', 'mousemove', '--window', identifier, 200, 600, 'click', '--repeat', 5, 5,
                           deadline=time.monotonic() + 10)
            proof['overage'] = window.observe_label(ui, identifier, 'Overage', 'zero-limit-overage', time.monotonic() + 30,
                present=('-2 credits remaining',))
            x, y, width, height = proof['overage']['text_bounds']
            geometry = window.geometry(identifier, time.monotonic() + 10)
            crop_width = geometry['size'][0] - x - 10
            crop = window.command('magick', args.out / 'zero-limit-overage.png', '-crop',
                f'{crop_width}x40+{x}+{y + height}', 'png:-',
                deadline=time.monotonic() + 10).stdout
            data = ['--tessdata-dir', os.environ['TESSDATA_PREFIX']] if os.environ.get('TESSDATA_PREFIX') else []
            amounts = subprocess.run([tools['tesseract'], 'stdin', 'stdout', *data, '-l', 'eng', '--psm', '6',
                '-c', 'tessedit_char_whitelist=0123456789abcdefghijklmnopqrstuvwxyz-. '],
                input=crop, capture_output=True, env=client_env, check=True, timeout=10).stdout.decode()
            amounts = ' '.join(amounts.split())
            require(all(value in amounts for value in ('2 credits used', '-2 credits remaining', '0 credits limit')),
                    f'Native amount line changed: {amounts}')
            proof['overage']['amount_line'] = amounts
            with fifo.open('w') as stream:
                stream.write(json.dumps({'kind': 'exit'}) + '\n')
            window.command('xdotool', 'mousemove', '--window', identifier, 200, 400, 'click', '--repeat', 10, 4,
                           deadline=time.monotonic() + 10)
            proof['retired'] = window.observe_label(ui, identifier, 'No usage reported by native harnesses',
                'closed-source', time.monotonic() + 30, absent=('61% used', 'Fixture Provider', 'Usage requires'))
            ui.terminate()
            ui.wait(timeout=10)
            host.stop()
            host = None
            proof['passed'] = True
        except BaseException as error:
            proof['failure'] = str(error)
            raise
        finally:
            for name in ('client.log', 'daemon.log', 'sshd.log'):
                if (root / name).exists():
                    shutil.copyfile(root / name, args.out / name)
            proof['cleanup'] = owned.close()
            (args.out / 'report.json').write_text(json.dumps(proof, indent=2) + '\n')
            jail = host_root / 'jail'
            if jail.exists():
                subprocess.run([native('umount'), '--lazy', jail], check=True, timeout=15)


if __name__ == '__main__':
    main()
