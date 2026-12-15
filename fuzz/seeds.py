#!/usr/bin/env python3
# Стартовые примеры для fuzz-целей: python3 fuzz/seeds.py . (из корня репозитория).
import os, sys, plistlib, struct
root = sys.argv[1]
C = os.path.join(root, 'fuzz', 'corpus')
def put(target, name, data):
    d = os.path.join(C, target); os.makedirs(d, exist_ok=True)
    open(os.path.join(d, name), 'wb').write(data)
def req(method, uri, body=b'', ctype=None, cseq=1):
    h = f'{method} {uri} RTSP/1.0\r\nCSeq: {cseq}\r\nUser-Agent: AirPlay/690.7.1\r\n'
    if ctype: h += f'Content-Type: {ctype}\r\n'
    if body: h += f'Content-Length: {len(body)}\r\n'
    return h.encode() + b'\r\n' + body
BP = 'application/x-apple-binary-plist'
info_q = plistlib.dumps({'qualifier': ['txtAirPlay']}, fmt=plistlib.FMT_BINARY)
fp1 = bytes([0x46,0x50,0x4c,0x59,3,1,1,0,0,0,0,4,2,0,2,0xbb])
fp2 = bytes([0x46,0x50,0x4c,0x59,3,1,3,0,0,0,0,0x98,1]) + bytes(range(131)) + bytes(range(1,21))
setup1 = plistlib.dumps({'ekey': bytes(72), 'eiv': bytes(16), 'timingPort': 7010, 'timingProtocol': 'NTP', 'name': 'iPhone', 'model': 'iPhone14,2', 'deviceID': 'AA:BB'}, fmt=plistlib.FMT_BINARY)
setup2 = plistlib.dumps({'streams': [{'type': 110, 'streamConnectionID': -12345}, {'type': 96, 'ct': 8, 'spf': 480, 'controlPort': 7011}]}, fmt=plistlib.FMT_BINARY)
teardown = plistlib.dumps({'streams': [{'type': 110}]}, fmt=plistlib.FMT_BINARY)
pin1 = plistlib.dumps({'method': 'pin', 'user': 'AA:BB'}, fmt=plistlib.FMT_BINARY)
session = b''.join([
    req('GET', '/info', info_q, BP, 1),
    req('POST', '/pair-setup', bytes(range(32)), None, 2),
    req('POST', '/pair-verify', bytes([1,0,0,0]) + bytes(range(64)), None, 3),
    req('POST', '/fp-setup', fp1, None, 4),
    req('POST', '/fp-setup', fp2, None, 5),
    req('SETUP', 'rtsp://x/1', setup1, BP, 6),
    req('SETUP', 'rtsp://x/1', setup2, BP, 7),
    req('GET_PARAMETER', 'rtsp://x/1', b'volume\r\n', 'text/parameters', 8),
    req('SET_PARAMETER', 'rtsp://x/1', b'volume: -11.5\r\n', 'text/parameters', 9),
    req('POST', '/pair-pin-start', b'', None, 10),
    req('POST', '/pair-setup-pin', pin1, BP, 11),
    req('FLUSH', 'rtsp://x/1', b'', None, 12),
    req('TEARDOWN', 'rtsp://x/1', teardown, BP, 13),
])
put('rtsp_session', 'session', session)
put('rtsp_session', 'info', b'GET /info RTSP/1.0\r\n\r\n')
for i, p in enumerate([info_q, setup1, setup2, teardown, pin1]):
    put('plist_body', f'p{i}', p)
# H.264: avcC и кадры AVCC из примера rotate.h264 (Annex B → длины)
raw = open(os.path.join(root, 'crates/stream/tests/data/rotate.h264'), 'rb').read()
units = [u for u in raw.split(b'\x00\x00\x00\x01') if u]
sps = [u for u in units if u[0] & 0x1f == 7][0]; pps = [u for u in units if u[0] & 0x1f == 8][0]
avcc = bytes([1, sps[1], sps[2], sps[3], 0xff, 0xe1]) + struct.pack('>H', len(sps)) + sps + bytes([1]) + struct.pack('>H', len(pps)) + pps
put('h264', 'avcc', avcc)
put('h264', 'sps', sps)
for i, u in enumerate([u for u in units if u[0] & 0x1f in (1, 5)][:4]):
    put('h264', f'frame{i}', struct.pack('>I', len(u)) + u)
put('h264', 'annexb', raw[:2000])
def pkt(ty, sub, payload, ts=1):
    h = bytearray(128); h[0:4] = struct.pack('<I', len(payload)); h[4] = ty; h[5] = sub
    h[8:16] = struct.pack('<Q', ts); h[56:60] = struct.pack('<f', 64.0); h[60:64] = struct.pack('<f', 48.0)
    return bytes(h) + payload
frames = [u for u in units if u[0] & 0x1f in (1, 5)][:3]
put('video_packets', 'stream', pkt(1, 0, avcc) + b''.join(pkt(0, 0x10 if f[0] & 0x1f == 5 else 0, struct.pack('>I', len(f)) + f) for f in frames) + pkt(2, 0, b'') + pkt(5, 0, b'x' * 8))
# ELD: конфигурация iPhone + кадры (длина байтом)
eld = open(os.path.join(root, 'crates/audio/tests/data/eld-64k.eld'), 'rb').read()
out = bytearray([0xf8, 0xe8, 0x50, 0x00]); pos = 0; n = 0
while pos < len(eld) and n < 8:
    l = struct.unpack('>H', eld[pos:pos+2])[0]; f = eld[pos+2:pos+2+l]; pos += 2 + l
    if l < 256: out += bytes([l]) + f; n += 1
put('eld_audio', 'iphone', bytes(out))
rtp = bytes([0x80, 0x60, 0, 1]) + struct.pack('>I', 480) + bytes(4) + bytes(range(40))
put('eld_audio', 'rtp', rtp)
put('pairing', 'setup_verify', bytes([0, 32]) + bytes(range(32)) + bytes([1, 68, 1, 0, 0, 0]) + bytes(range(64)) + bytes([1, 68, 0, 0, 0, 0]) + bytes(64))
put('srp_pin', 'lengths', bytes([255]) + bytes(range(255)) + bytes([20]) + bytes(20) + bytes([32]) + bytes(32) + bytes([16]) + bytes(16))
put('fairplay', 'msgs', fp2 + bytes(range(72)))
put('fairplay', 'setup', fp1)
