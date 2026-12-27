#!/usr/bin/env bash
# Wayland portal-client runtime test (no compositor): mock Screenshot portal service.
set -euo pipefail
BIN="${SKYDRIVE_BIN:-/build/release/skydrive}"
export SKYDRIVE_HOME=/tmp/sdhome-wl
export SKYDRIVE_HUD=0
export WAYLAND_DISPLAY="${WAYLAND_DISPLAY:-wayland-0}"
unset DISPLAY
rm -rf "$SKYDRIVE_HOME"

python3 /src/scripts/linux-runtime-test/mock_portal.py > /tmp/mock_portal.log 2>&1 &
MOCK_PID=$!
trap 'kill $MOCK_PID ${MOCK2_PID:-} 2>/dev/null || true' EXIT
for _ in $(seq 1 50); do grep -q MOCK_PORTAL_READY /tmp/mock_portal.log 2>/dev/null && break; sleep 0.1; done
grep -q MOCK_PORTAL_READY /tmp/mock_portal.log || { cat /tmp/mock_portal.log; exit 1; }

echo "== self-check (Wayland) =="
"$BIN" self-check --json > /tmp/wl-selfcheck.json
python3 - <<'PY'
import json
d=json.load(open('/tmp/wl-selfcheck.json'))
print({k:d[k] for k in ['ok','backend','capabilities','permissions','capture_performed']})
cap=d['capabilities']
assert cap['wayland'] is True and cap['capture'] is True and cap['input'] is False, cap
PY

echo "== daemon start =="
"$BIN" daemon start
sleep 1
"$BIN" daemon status > /tmp/wl-status.json
python3 - <<'PY'
import json
d=json.load(open('/tmp/wl-status.json'))
print('running',d['running'],'phase',d['phase'],'degraded',d['degraded'],'capabilities',d['capabilities'],'displays',[(x['monitor_id'],x['width'],x['height']) for x in d['displays']])
assert d['running'] and d['phase'] in ('running', 'degraded')
assert d['capabilities']['wayland'] and d['capabilities']['capture'] and not d['capabilities']['input']
assert 'input:unavailable' in d['degraded']
PY

echo "== observe via portal Screenshot =="
"$BIN" observe --json --out /tmp/wl-shot.png > /tmp/wl-obs.json
python3 - <<'PY'
import json
d=json.load(open('/tmp/wl-obs.json'))
print('ok',d['ok'],'monitor',d.get('monitor_id'),'image',d.get('image'),'bytes',d.get('bytes'),'degraded',d.get('degraded'))
assert d['ok'], d
img=d['image']
assert (img['width'], img['height']) == (64, 48), img
assert d['bytes'] > 0
PY
python3 -c "import struct; b=open('/tmp/wl-shot.png','rb').read(); print('png', struct.unpack('>II', b[16:24]), 'bytes', len(b)); assert struct.unpack('>II', b[16:24]) == (64,48)"

echo "== act is typed input_unavailable on Wayland =="
"$BIN" act '{"click":{"target":{"x":10,"y":10}}}' > /tmp/wl-act.json || true
python3 - <<'PY'
import json
d=json.load(open('/tmp/wl-act.json'))
print('act error:', d.get('error'))
assert d['ok'] is False and d['error']['code'] == 'input_unavailable', d
PY

echo "== portal cancel -> capture_denied =="
kill "$MOCK_PID" 2>/dev/null || true
sleep 0.3
MOCK_PORTAL_RESPONSE=1 python3 /src/scripts/linux-runtime-test/mock_portal.py > /tmp/mock_portal2.log 2>&1 &
MOCK2_PID=$!
for _ in $(seq 1 50); do grep -q MOCK_PORTAL_READY /tmp/mock_portal2.log 2>/dev/null && break; sleep 0.1; done
"$BIN" observe --json > /tmp/wl-cancel.json || true
python3 - <<'PY'
import json
d=json.load(open('/tmp/wl-cancel.json'))
print('cancel error:', d.get('error'))
assert d['ok'] is False and d['error']['code'] == 'capture_denied', d
assert 'cancelled or denied' in d['error']['message'], d
PY

echo "== stop --final =="
"$BIN" daemon stop --final
