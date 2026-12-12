import sys, struct, av, numpy as np
src, dst = sys.argv[1], sys.argv[2]
data = open(src, 'rb').read()
ctx = av.CodecContext.create('aac', 'r')
ctx.extradata = bytes.fromhex('f8e85000')
ctx.sample_rate = 44100
ctx.layout = 'stereo'
out = []
pos = 0; n = 0
while pos < len(data):
    l = struct.unpack('>H', data[pos:pos+2])[0]; pos += 2
    pkt = av.Packet(data[pos:pos+l]); pos += l; n += 1
    for fr in ctx.decode(pkt):
        a = fr.to_ndarray()  # (2, samples) float planar
        out.append(a.T.copy())
for fr in ctx.decode(None):
    out.append(fr.to_ndarray().T.copy())
pcm = np.concatenate(out).astype('<f4')
pcm.tofile(dst)
print(src, 'packets', n, 'samples', pcm.shape, 'max', float(abs(pcm).max()))
