"""Verify passive usage capture, SSH subscription and the shared native mobile usage grid.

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
    now_ms = int(time.time() * 1000)
    return {'sequence': sequence, 'accounts': [{
        'account': {'provider_id': 'fixture-provider', 'provider_name': 'Fixture Provider',
                    'account_id': 'private-single-account', 'account_label': 'hidden@example.test'},
        'observed_at_ms': now_ms - 60_000,
        'observation': {'state': 'available', 'source_at_ms': None, 'windows': [
            {'id': '01-five-hour', 'label': 'Five hour', 'unit': {'kind': 'fraction'},
             'used': fraction, 'remaining': None, 'limit': None,
             'resets_at_ms': 1796904000000, 'duration_seconds': 18000,
             'notes': ['Applies only to coding models', 'Models: code-large and code-small'],
             'limited': False, 'observed_at_ms': now_ms - 600_000},
            {'id': '02-weekly', 'label': 'Weekly', 'unit': {'kind': 'tokens'},
             'used': 12000.0, 'remaining': None, 'limit': 50000.0,
             'resets_at_ms': 1796983200000, 'duration_seconds': 604800,
             'notes': ['Combined across model families'], 'limited': None, 'observed_at_ms': now_ms - 60_000},
            {'id': '03-overage', 'label': 'Overage', 'unit': {'kind': 'credits'},
             'used': 2.0, 'remaining': -2.0, 'limit': 0.0,
             'resets_at_ms': None, 'duration_seconds': None, 'notes': [], 'limited': True, 'observed_at_ms': 0},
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
            cwd = host_root / 'omp-fixture'
            cwd.mkdir(mode=0o700)
            fifo = cwd / 'commands'
            os.mkfifo(fifo, 0o600)
            seed = cwd / 'usage.json'
            seed.write_text(json.dumps(version_report()))
            actor = host_root / 'omp-actor.py'
            actor.write_text(ACTOR)
            runner = freeze(native('sh'), host_root / 'omp')
            wrapper = host_root / 'bin/omp'
            wrapper.write_text(f'#!{runner}\n"{native(sys.executable)}" -I -S "{actor}" "$PWD/commands" "$PWD/usage.json"\n')
            wrapper.chmod(0o500)
            registry = host.request(host.session_endpoint, 'inspect')['registry']
            workspace, = registry['workspaces']
            opened = host.request(host.session_endpoint, 'window_create', workspace_id=workspace['id'],
                expected_revision=workspace['revision'], name='Usage fixture', spec={
                    'argv': [str(host.bkpr), 'run', 'omp'], 'cwd': str(cwd), 'home': str(home),
                    'isolated_environment': True, 'size': SIZE, 'title': 'Usage fixture'})
            for index in range(8):
                host.request(host.session_endpoint, 'workspace_create',
                             name='Destination' if index == 7 else f'Scroll fixture {index + 1}', initial=None)

            def ready():
                require(not (home / 'failed').exists(), (home / 'failed').read_text() if (home / 'failed').exists() else '')
                return (home / 'ready').is_file()

            def publish(update, label):
                with fifo.open('w') as stream:
                    stream.write(json.dumps({'kind': 'update', 'report': update}) + '\n')
                wait_for(lambda: ((home / 'updated').is_file()
                         and (home / 'updated').read_text() == str(update['sequence']))
                         or (home / 'failed').exists(), label)
                ready()

            wait_for(ready, 'launch-authenticated usage observation')
            original = host.request(host.session_endpoint, 'usage', after=None, wait_ms=0, curated=True)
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

            def quantity_age(caption, minutes, label, present=()):
                observed = window.click_label(ui, identifier, 'Quantity observed', label,
                    time.monotonic() + 10, below=(caption, 100), observe_only=True, present=present)
                x, y, width, height = observed['text_bounds']
                geometry = window.geometry(identifier, time.monotonic() + 10)
                left = x + width
                crop = window.command('magick', args.out / f'{label}.png', '-crop',
                    f'{geometry["size"][0] - left - 10}x{height + 8}+{left}+{max(0, y - 4)}',
                    '-resize', '400%', '-bordercolor', 'white', '-border', '40', 'png:-',
                    deadline=time.monotonic() + 10).stdout
                data = ['--tessdata-dir', os.environ['TESSDATA_PREFIX']] if os.environ.get('TESSDATA_PREFIX') else []
                text = subprocess.run([tools['tesseract'], 'stdin', 'stdout', *data, '-l', 'eng', '--psm', '13',
                    '-c', 'tessedit_char_whitelist=0123456789mago '],
                    input=crop, capture_output=True, env=client_env, check=True, timeout=10).stdout.decode()
                require(''.join(text.split()) == f'{minutes}mago', f'Quantity age changed: {text}')
                return {**observed, 'age_minutes': minutes}

            def open_tile(label):
                # Tiles carry no text: open the first one just below the page title, once no
                # notice or version warning is left from before the observation.
                heading = window.observe_label(ui, identifier, 'push-source', f'{label}-grid',
                    time.monotonic() + 30,
                    absent=('Cached observations', 'No usage reported', 'Usage requires', 'Manage sessions'))
                x, y, _, height = heading['text_bounds']
                window.command('xdotool', 'mousemove', '--window', identifier, x + 30, y + height // 2 + 61,
                               'click', 1, deadline=time.monotonic() + 10)
                return heading

            def close_details():
                window.command('xdotool', 'key', '--window', identifier, 'Escape', deadline=time.monotonic() + 10)

            window.click_label(ui, identifier, 'push-source', 'home-ready', time.monotonic() + 30)
            proof['unsupported'] = window.observe_label(ui, identifier, 'Usage requires Omp 99.0.0 or later',
                'unsupported-native-version', time.monotonic() + 30,
                present=('Reported version: unknown',), absent=('hidden@example.test', '0% used'))
            publish(report(2, 0.34), 'supported usage observation receipt')
            supported = host.request(host.session_endpoint, 'usage', after=None, wait_ms=0, curated=True)
            current = next(candidate for candidate in supported['sources'] if candidate['launch_id'] == source['launch_id'])
            require(len(current['report']['accounts'][0]['observation']['windows']) == 3,
                    'Backend lost an independently reported window')
            proof['collapsed'] = open_tile('collapsed-usage')
            proof['live'] = window.observe_label(ui, identifier, '34% used', 'live-usage', time.monotonic() + 30,
                present=('Fixture Provider', 'Five hour', 'Weekly',
                         'Applies only to coding models', 'code-large and code-small'),
                absent=('hidden@example.test', 'Usage requires'))
            update = report(3, 0.61)
            update['accounts'][0]['observation']['windows'] = update['accounts'][0]['observation']['windows'][:1]
            publish(update, 'native usage update receipt')
            proof['updated'] = window.observe_label(ui, identifier, '61% used', 'updated-usage', time.monotonic() + 30,
                absent=('34% used', 'hidden@example.test'))
            peer_home = host_root / 'omp-peer'
            peer_home.mkdir(mode=0o700)
            peer_cwd = host_root / 'omp-peer-fixture'
            peer_cwd.mkdir(mode=0o700)
            peer_fifo = peer_cwd / 'commands'
            os.mkfifo(peer_fifo, 0o600)
            peer_report = report(1, 0.28)
            peer_account = peer_report['accounts'][0]
            peer_windows = peer_account['observation']['windows']
            peer_account['observation']['windows'] = peer_windows[:1]
            peer_windows[0]['observed_at_ms'] -= 600_000
            (peer_cwd / 'usage.json').write_text(json.dumps(peer_report))
            current_registry = host.request(host.session_endpoint, 'inspect')['registry']
            current_workspace = next(item for item in current_registry['workspaces'] if item['id'] == workspace['id'])
            host.request(host.session_endpoint, 'window_create', workspace_id=workspace['id'],
                expected_revision=current_workspace['revision'], name='Older usage fixture', spec={
                    'argv': [str(host.bkpr), 'run', 'omp'], 'cwd': str(peer_cwd), 'home': str(peer_home),
                    'isolated_environment': True, 'size': SIZE, 'title': 'Older usage fixture'})
            wait_for(lambda: (peer_home / 'ready').is_file(), 'second launch-authenticated quota observation')
            peer_launch = (peer_home / 'ready').read_text()
            pair = host.request(host.session_endpoint, 'usage', after=None, wait_ms=0, curated=True)
            section, = pair['providers']
            summary, = section['summary']
            require(len(summary['reports']) == 2 and len(section['details']) == 2,
                    'Two live originals did not contribute to one account Summary')
            proof['curated_summary'] = window.observe_label(ui, identifier, '2 agents', 'curated-summary',
                time.monotonic() + 20, present=('61% used',), absent=('28% used',))
            window.click_label(ui, identifier, 'original observations', 'switch-details', time.monotonic() + 20)
            initial_launch = pair['sources'][section['details'][0]['reports'][0][0]]['launch_id']
            first_amount = '28% used' if initial_launch == peer_launch else '61% used'
            second_amount = '61% used' if initial_launch == peer_launch else '28% used'
            proof['first_original'] = window.observe_label(ui, identifier, first_amount, 'first-original',
                time.monotonic() + 20)
            proof['second_original'] = window.observe_label(ui, identifier, second_amount, 'second-original',
                time.monotonic() + 20, present=('Quantity observed',))
            with peer_fifo.open('w') as stream:
                stream.write(json.dumps({'kind': 'exit'}) + '\n')
            peer_retired = host.request(host.session_endpoint, 'usage', wait_ms=5000, curated=True,
                                       after={key: pair[key] for key in ('instance_id', 'revision')})
            require(peer_retired['revision'] > pair['revision']
                    and [item['launch_id'] for item in peer_retired['sources']] == [source['launch_id']],
                    'Secondary launch did not withdraw independently')
            window.command('xdotool', 'mousemove', '--window', identifier, 200, 400, 'click', '--repeat', 20, 4,
                           deadline=time.monotonic() + 10)
            proof['details_withdrawal'] = window.observe_label(ui, identifier, '61% used', 'withdrawn-original',
                time.monotonic() + 20, present=('Show summary',), absent=('28% used',))
            window.click_label(ui, identifier, 'Show summary', 'switch-summary', time.monotonic() + 20)

            countdown = report(4, 0.61)
            countdown['accounts'][0]['observation']['windows'][0]['resets_at_ms'] = int(time.time() * 1000) + 4000
            publish(countdown, 'countdown observation receipt')
            proof['countdown_pending'] = window.click_label(ui, identifier, 'Resets in', 'pending-reset',
                time.monotonic() + 10, below=('Five hour', 140), observe_only=True)
            proof['countdown_due'] = window.click_label(ui, identifier, 'Reset due', 'due-reset',
                time.monotonic() + 10, below=('Five hour', 140), observe_only=True, present=('61% used',))
            unchanged = host.request(host.session_endpoint, 'usage', after=None, wait_ms=0, curated=True)
            retained = next(candidate for candidate in unchanged['sources'] if candidate['launch_id'] == source['launch_id'])
            require(retained['report']['sequence'] == 4
                    and retained['report']['accounts'][0]['observation']['windows'][0]['used'] == 0.61,
                    'Passing a reset deadline must not refill the native observation')
            window.command('xdotool', 'mousemove', '--window', identifier, 200, 600, 'click', '--repeat', 2, 5,
                           deadline=time.monotonic() + 10)
            proof['overage'] = window.observe_label(ui, identifier, 'Overage', 'zero-limit-overage', time.monotonic() + 30,
                present=('-2 credits remaining',))
            x, y, width, height = proof['overage']['text_bounds']
            geometry = window.geometry(identifier, time.monotonic() + 10)
            crop_width = geometry['size'][0] - x - 10
            # Only the amount line: the limited bar's rim above it breaks up the recognized text.
            crop = window.command('magick', args.out / 'zero-limit-overage.png', '-crop',
                f'{crop_width}x20+{x}+{y + height + 13}', '-resize', '300%', 'png:-',
                deadline=time.monotonic() + 10).stdout
            data = ['--tessdata-dir', os.environ['TESSDATA_PREFIX']] if os.environ.get('TESSDATA_PREFIX') else []
            amounts = subprocess.run([tools['tesseract'], 'stdin', 'stdout', *data, '-l', 'eng', '--psm', '7',
                '-c', 'tessedit_char_whitelist=0123456789abcdefghijklmnopqrstuvwxyz-. '],
                input=crop, capture_output=True, env=client_env, check=True, timeout=10).stdout.decode()
            amounts = ' '.join(amounts.split())
            require(all(value in amounts for value in ('2 credits used', '-2 credits remaining', '0 credits limit')),
                    f'Native amount line changed: {amounts}')
            proof['overage']['amount_line'] = amounts
            inventory = report(5, 0.61)
            inventory['accounts'][0]['observation']['windows'][0]['observed_at_ms'] = int(time.time() * 1000) - 650_000
            bucket = {'id': '04-banked', 'label': 'Banked resets', 'unit': {'kind': 'resets'},
                'used': None, 'remaining': 5.0, 'limit': None, 'resets_at_ms': None,
                'duration_seconds': None, 'notes': ['Banked inventory; expiry is not a refill'],
                'limited': None, 'next_expiry_at_ms': int(time.time() * 1000) + 5000,
                'observed_at_ms': int(time.time() * 1000) - 1_200_000}
            inventory['accounts'][0]['observation']['windows'].append(bucket)
            publish(inventory, 'native banked inventory receipt')
            proof['expiry_pending'] = window.observe_label(ui, identifier, 'Next expiry in', 'pending-expiry',
                time.monotonic() + 10, present=('Banked resets', '5 resets remaining'))
            proof['expiry_elapsed'] = window.observe_label(ui, identifier, 'Next expiry elapsed', 'elapsed-expiry',
                time.monotonic() + 10, present=('5 resets remaining',))
            unchanged = host.request(host.session_endpoint, 'usage', after=None, wait_ms=0, curated=True)
            retained = next(candidate for candidate in unchanged['sources'] if candidate['launch_id'] == source['launch_id'])
            require(retained['report']['sequence'] == 5
                    and retained['report']['accounts'][0]['observation']['windows'][-1]['remaining'] == 5.0,
                    'Passing expiry must not decrement banked inventory')
            old_quantity = inventory['accounts'][0]['observation']['windows'][0]['observed_at_ms']
            inventory['sequence'] = 6
            inventory['accounts'][0]['observed_at_ms'] = int(time.time() * 1000)
            inventory['accounts'][0]['observation']['windows'].append({
                'id': '05-daily', 'label': 'Daily', 'unit': {'kind': 'fraction'}, 'used': 0.71,
                'remaining': None, 'limit': None, 'resets_at_ms': int(time.time() * 1000) + 86_400_000,
                'duration_seconds': 86_400, 'notes': ['Daily-only update'], 'limited': None,
                'observed_at_ms': int(time.time() * 1000) - 60_000})
            publish(inventory, 'daily-only younger sample receipt')
            window.command('xdotool', 'mousemove', '--window', identifier, 200, 400, 'click', '--repeat', 20, 4,
                           deadline=time.monotonic() + 10)
            proof['older_quantity'] = quantity_age('Five hour', 10, 'older-quantity', present=('61% used',))
            close_details()
            proof['closed'] = window.observe_label(ui, identifier, 'push-source',
                'usage-closed', time.monotonic() + 10, absent=('Quantity observed',))
            wait_for(lambda: int(time.time() * 1000) >= old_quantity + 660_000,
                     'closed quantity display deadline')
            open_tile('reopened-usage')
            proof['reopened'] = quantity_age('Five hour', 11, 'usage-onscreen')
            # Reported last, shown second: the shortest window comes first.
            proof['younger_daily'] = quantity_age('Daily', 1, 'younger-daily')
            require(proof['reopened']['text_bounds'][1] < proof['younger_daily']['text_bounds'][1],
                    'Daily quota is not listed after the five-hour one')
            proof['daily_before_weekly'] = window.click_label(ui, identifier, 'Weekly', 'weekly-after-daily',
                time.monotonic() + 10, below=('Daily', 260), observe_only=True)
            # The elapsed-expiry line wraps before this age at phone width.
            proof['older_banked'] = window.click_label(ui, identifier, '20m ago', 'older-banked',
                time.monotonic() + 10, below=('Banked resets', 100), observe_only=True, present=('5 resets remaining',))
            measured = host.request(host.session_endpoint, 'usage', after=None, wait_ms=0, curated=True)
            measured = next(candidate for candidate in measured['sources'] if candidate['launch_id'] == source['launch_id'])
            require(measured['report']['accounts'][0]['observation']['windows'][0]['observed_at_ms'] == old_quantity,
                    'Daily-only publication changed the older quantity sample')
            close_details()
            window.observe_label(ui, identifier, 'push-source', 'closed-before-leaving', time.monotonic() + 10,
                absent=('Quantity observed',))
            window.command('xdotool', 'mousemove', '--window', identifier, 35, 35, 'click', 1,
                           deadline=time.monotonic() + 10)
            proof['paused'] = window.observe_label(ui, identifier, 'Manage sessions', 'paused-usage',
                time.monotonic() + 10)
            inventory['sequence'] = 7
            bucket['remaining'] = 0.0
            bucket['next_expiry_at_ms'] = None
            bucket['observed_at_ms'] = 0
            publish(inventory, 'zero banked inventory receipt')
            window.click_label(ui, identifier, 'push-source', 'resume-session', time.monotonic() + 10)
            open_tile('resumed-usage')
            proof['expiry_unknown'] = window.observe_label(ui, identifier, 'resets remaining', 'zero-banked',
                time.monotonic() + 10, present=('Next expiry unknown',), absent=('Next expiry elapsed',))
            x, y, width, height = proof['expiry_unknown']['text_bounds']
            left = max(0, x - 24)
            crop = window.command('magick', args.out / 'zero-banked.png', '-crop',
                f'{x + width + 8 - left}x{height + 8}+{left}+{max(0, y - 4)}', 'png:-',
                deadline=time.monotonic() + 10).stdout
            zero = subprocess.run([tools['tesseract'], 'stdin', 'stdout', *data, '-l', 'eng', '--psm', '7',
                '-c', 'tessedit_char_whitelist=0123456789abcdefghijklmnopqrstuvwxyz '],
                input=crop, capture_output=True, env=client_env, check=True, timeout=10).stdout.decode()
            require(' '.join(zero.split()) == '0 resets remaining', f'Zero inventory changed: {zero}')
            inventory['sequence'] = 8
            bucket['remaining'] = None
            bucket['observed_at_ms'] = int(time.time() * 1000) + 60_000
            publish(inventory, 'unknown banked inventory receipt')
            proof['inventory_unknown'] = window.observe_label(ui, identifier, 'Usage unknown', 'unknown-banked',
                time.monotonic() + 10, present=('Next expiry unknown',), absent=('resets remaining',))
            prior = host.request(host.session_endpoint, 'usage', after=None, wait_ms=0, curated=True)
            require(any(item['launch_id'] == source['launch_id'] for item in prior['sources']),
                    'Fixture launch disappeared before exit')
            with fifo.open('w') as stream:
                stream.write(json.dumps({'kind': 'exit'}) + '\n')
            retired = host.request(host.session_endpoint, 'usage', wait_ms=5000, curated=True,
                                   after={key: prior[key] for key in ('instance_id', 'revision')})
            require(retired['instance_id'] == prior['instance_id']
                    and retired['revision'] > prior['revision']
                    and not retired['sources'] and not retired['providers'],
                    'Closed launch still contributes to usage')
            proof['retired_snapshot'] = retired
            proof['retired'] = window.observe_label(ui, identifier, 'No usage reported', 'withdrawn-usage',
                time.monotonic() + 30, absent=('61% used', 'Five hour', 'Weekly', 'Overage'))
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
