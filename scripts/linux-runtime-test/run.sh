#!/usr/bin/env bash
# Runs inside the Linux container: Xvfb + GTK fixture + skydrive daemon.
set -euo pipefail
DIR="$(cd "$(dirname "$0")" && pwd)"
BIN="${SKYDRIVE_BIN:-$DIR/../../target/release/skydrive}"
export DISPLAY=:99
export SKYDRIVE_HOME=/tmp/sdhome
export SKYDRIVE_HUD=0
export NO_AT_BRIDGE=0
rm -rf "$SKYDRIVE_HOME"

Xvfb :99 -screen 0 1600x900x24 -nolisten tcp >/tmp/xvfb.log 2>&1 &
XVFB_PID=$!
trap 'kill $XVFB_PID ${APP_PID:-} 2>/dev/null || true' EXIT
sleep 1
echo "== X11 =="
xdpyinfo | grep -E "^dimensions|XTEST" || true

python3 "$DIR/fixture.py" >/tmp/app.log 2>&1 &
APP_PID=$!
for _ in $(seq 1 50); do grep -q APP_READY /tmp/app.log 2>/dev/null && break; sleep 0.1; done
echo "== fixture =="; head -2 /tmp/app.log

echo "== self-check =="
"$BIN" self-check --json | python3 -c "import sys,json; d=json.load(sys.stdin); print({k:d[k] for k in ['ok','backend','capabilities','permissions','capture_performed']})"

echo "== daemon start =="
"$BIN" daemon start
sleep 1
"$BIN" daemon status | python3 -c "import sys,json; d=json.load(sys.stdin); print('running',d['running'],'phase',d['phase'],'degraded',d['degraded'],'capabilities',d['capabilities'],'displays',[(x['monitor_id'],x['width'],x['height']) for x in d['displays']])"

echo "== observe =="
"$BIN" observe --json --out /tmp/shot.png > /tmp/obs.json
python3 - <<'PY'
import json
d=json.load(open('/tmp/obs.json'))
els=d.get('elements') or []
print('ok', d['ok'], 'image', d.get('image'), 'bytes', d.get('bytes'), 'degraded', d.get('degraded'), 'focused', d.get('focused'))
print('elements', len(els))
for e in els[:12]:
    print('  ', e['ref'], e['role'], repr(e.get('title',''))[:32], e['frame'], repr(e.get('value'))[:24])
open('/tmp/obs_refs.json','w').write(json.dumps([
    {'ref': e['ref'], 'role': e['role'], 'title': e.get('title','')} for e in els]))
PY
python3 -c "import struct; b=open('/tmp/shot.png','rb').read(); print('png', struct.unpack('>II', b[16:24]), 'bytes', len(b))"

echo "== press button via AT-SPI =="
BTN=$(python3 - <<'PY'
import json
els=json.load(open('/tmp/obs_refs.json'))
for e in els:
    if e['title']=='Press Me': print(e['ref']); break
PY
)
echo "button ref=$BTN"
if [ -n "$BTN" ]; then
  "$BIN" act "{\"press\":{\"ref\":\"$BTN\"},\"return_observation\":true}" > /tmp/press.json
  python3 - <<'PY'
import json, sys
d=json.load(open('/tmp/press.json'))
print('press ok', d['ok'], 'landed', d['landed'], 'step error', d['results'][0].get('error'))
obs=d.get('observation') or {}
labels=[e.get('value') for e in (obs.get('elements') or []) if 'label' in e['role'].lower()]
print('label values after press:', labels[:4])
assert d['ok'] and d['landed'], 'AT-SPI press did not land'
assert labels and labels[0] == 'count: 1', f'label did not update after press: {labels}'
PY
  grep -m1 PRESSED /tmp/app.log || { echo "fixture did not receive the button press"; exit 1; }
fi

echo "== focus + click + type via XTest =="
ENTRY=$(python3 - <<'PY'
import json
els=json.load(open('/tmp/obs_refs.json'))
for e in els:
    if e['role'] in ('text','entry') or 'text' in e['role']: print(e['ref']); break
PY
)
echo "entry ref=$ENTRY"
if [ -n "$ENTRY" ]; then
  "$BIN" act "{\"click\":{\"target\":{\"ref\":\"$ENTRY\"}}}" | python3 -c "import sys,json; d=json.load(sys.stdin); print('click ok',d['ok'],'landed',d['landed'],'err',d['results'][0].get('error'))"
  "$BIN" act '{"type":{"text":"hello skydrive"}}' | python3 -c "import sys,json; d=json.load(sys.stdin); print('type ok',d['ok'],'landed',d['landed'],'err',d['results'][0].get('error'))"
  "$BIN" observe --json > /tmp/after_type.json
  python3 - <<'PY'
import json
d=json.load(open('/tmp/after_type.json'))
focused=d.get('focused')
print('focused after type:', focused)
assert focused and focused.get('value') == 'hello skydrive', 'XTest typing did not reach the entry'
PY
fi

echo "== session_stop / session_resume via daemon socket =="
python3 - "$BIN" <<'PY'
import json, socket, subprocess, sys
B = sys.argv[1]
st = json.loads(subprocess.run([B, "daemon", "status"], capture_output=True, text=True).stdout)
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(st["daemon"]["socket"])
def call(tool, args):
    s.sendall((json.dumps({"tool": tool, "args": args}) + "\n").encode())
    buf = b""
    while not buf.endswith(b"\n"):
        buf += s.recv(1 << 20)
    return json.loads(buf)
stop = call("session_stop", {})
resume = call("session_resume", {})
print("session_stop:", stop.get("ok"), "session_resume:", resume)
assert stop.get("ok") is True
assert resume.get("ok") is True and resume.get("can_accept_actions") is True
PY

echo "== recording + replay =="
"$BIN" record start --json > /tmp/rec-start.json
python3 - <<'PY'
import json
d=json.load(open('/tmp/rec-start.json'))
print('record start:', {k:d.get(k) for k in ('ok','id','dir')})
assert d.get('ok') and d.get('id') and d.get('dir')
open('/tmp/rec-dir.txt','w').write(d['dir'])
PY
"$BIN" observe --json --roi 10,10,200,120 >/dev/null
"$BIN" observe --json --format jpeg --roi 10,10,120,80 >/dev/null
"$BIN" act '{"type":{"text":"recorded-secret"}}' >/dev/null
"$BIN" record stop --json > /tmp/rec-stop.json
python3 - <<'PY'
import json, os, glob
d=json.load(open('/tmp/rec-stop.json'))
print('record stop:', {k:d.get(k) for k in ('ok','id','dir','bytes','events','frames','dropped')})
assert d.get('ok') and d['events'] >= 3 and d['frames'] >= 2 and d['bytes'] > 0
rdir=d['dir']
meta=json.load(open(os.path.join(rdir, 'meta.json')))
for key in ('version','started_at','ended_at','monitors','capabilities','skydrive_version'):
    assert key in meta, f'meta missing {key}: {meta}'
assert meta.get('unclean') is not True
lines=[json.loads(l) for l in open(os.path.join(rdir, 'events.jsonl')) if l.strip()]
kinds=[l.get('kind') for l in lines]
assert 'record_start' in kinds and 'record_stop' in kinds, kinds
raw=open(os.path.join(rdir, 'events.jsonl')).read()
assert 'recorded-secret' not in raw, 'typed text leaked into events.jsonl'
assert 'text_len' in raw, 'redacted type detail missing'
frames=glob.glob(os.path.join(rdir, 'frames', '*'))
print('frames:', [os.path.basename(f) for f in frames])
assert any(f.endswith('.png') for f in frames) and any(f.endswith('.jpg') for f in frames), frames
assert all(os.path.getsize(f) > 0 for f in frames)
PY
REC_DIR=$(cat /tmp/rec-dir.txt)
"$BIN" replay "$REC_DIR" --json > /tmp/replay.json
python3 - <<'PY'
import json, os
r=json.load(open('/tmp/replay.json'))
print('replay events:', len(r.get('events', [])), 'frames:', len(r.get('frames', {})))
assert len(r.get('events', [])) >= 3
fmap=r.get('frames') or {}
assert len(fmap) >= 2 and all(os.path.isfile(p) for p in fmap.values()), fmap
PY

echo "== events =="
"$BIN" events --jsonl | tail -3

echo "== stop --final =="
"$BIN" daemon stop --final
sleep 0.3
echo "== app log tail =="; tail -4 /tmp/app.log
