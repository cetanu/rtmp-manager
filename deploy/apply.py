#!/usr/bin/python3
import shutil
import subprocess
import tempfile
from pathlib import Path
from deployment import config, release, run, service, unit

HERE = Path(__file__).resolve().parent
app = config(HERE)['rtmp_proxy']
ffmpeg = app['ffmpeg']
ffmpeg_changed = False
ffmpeg_bin = shutil.which('ffmpeg')
ffprobe_bin = shutil.which('ffprobe')
needs_ffmpeg = ffmpeg_bin is None or ffprobe_bin is None
if not needs_ffmpeg:
    version = subprocess.run([ffmpeg_bin, '-version'], capture_output=True, text=True, check=False)
    needs_ffmpeg = version.returncode != 0 or 'johnvansickle.com' in version.stdout
if needs_ffmpeg:
    run('install', '-d', '-m', '0755', '/usr/local/bin')
    with tempfile.TemporaryDirectory(prefix='ffmpeg-') as tmpdir:
        tmp = Path(tmpdir)
        archive = tmp / 'ffmpeg.tar.xz'
        run('curl', '--fail', '--silent', '--show-error', '--location', ffmpeg['source_url'], '-o', str(archive))
        run('tar', '-xJf', str(archive), '-C', str(tmp), '--wildcards', '*/bin/ffmpeg', '*/bin/ffprobe')
        for binary in ['ffmpeg', 'ffprobe']:
            source = next(tmp.glob('*/bin/' + binary))
            target = Path('/usr/local/bin') / binary
            staged = target.with_name('.' + binary + '.next')
            shutil.copy2(source, staged)
            staged.chmod(0o755)
            staged.replace(target)
    ffmpeg_changed = True
shared = Path('/opt/apps/rtmp-proxy/shared')
shared.mkdir(parents=True, exist_ok=True)
shared.chmod(0o700)
# Provision an empty SQLite database; the application applies its embedded schema
# and creates defaults on first start. Never replace existing application data.
database = shared / 'config.sqlite3'
if not database.exists():
    database.touch(mode=0o600)
changed = release(app['release_url'], app['release_url'] + '.sha256', '/opt/apps/rtmp-proxy', 'rtmp-proxy')
changed |= ffmpeg_changed
changed |= unit(HERE / 'files/rtmp-proxy.service', 'rtmp-proxy.service')
service('rtmp-proxy.service', changed, ['/opt/apps/rtmp-proxy/current/rtmp-proxy', '/usr/local/bin/ffmpeg', '/usr/local/bin/ffprobe', '/etc/systemd/system/rtmp-proxy.service'])

run('curl', '--fail', '--silent', '--show-error', '--retry', '30', '--retry-delay', '1', '--retry-connrefused', 'http://127.0.0.1:3000/')
