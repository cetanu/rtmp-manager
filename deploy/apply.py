#!/usr/bin/python3
from pathlib import Path
from deployment import config, release, run, service, unit

HERE = Path(__file__).resolve().parent
app = config(HERE)['rtmp_proxy']
ffmpeg = app['ffmpeg']
ffmpeg_changed = False
if run('sh', '-c', 'command -v ffmpeg >/dev/null && command -v ffprobe >/dev/null', check=False).returncode != 0:
    run('install', '-d', '-m', '0755', '/usr/local/bin')
    run('curl', '--fail', '--silent', '--show-error', '--location', ffmpeg['source_url'], '-o', '/tmp/ffmpeg.tar.xz')
    run('tar', '-xJf', '/tmp/ffmpeg.tar.xz', '-C', '/tmp', '--wildcards', '*/ffmpeg', '*/ffprobe')
    for binary in ['ffmpeg', 'ffprobe']:
        source = next(Path('/tmp').glob('ffmpeg-*-static/' + binary))
        target = Path('/usr/local/bin') / binary
        source.replace(target)
        target.chmod(0o755)
    Path('/tmp/ffmpeg.tar.xz').unlink(missing_ok=True)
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
