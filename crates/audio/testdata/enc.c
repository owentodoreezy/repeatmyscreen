// Кодер AAC-ELD для тестовых данных: s16le стерео 44100 → кадры [u16 BE длина][данные].
#include <stdio.h>
#include <stdlib.h>
#include "aacenc_lib.h"
int main(int argc, char **argv) {
    if (argc < 4) { fprintf(stderr, "enc in.raw out.eld bitrate [afterburner]\n"); return 1; }
    FILE *in = fopen(argv[1], "rb"), *out = fopen(argv[2], "wb");
    HANDLE_AACENCODER h;
    if (aacEncOpen(&h, 0, 2) != AACENC_OK) return 2;
    aacEncoder_SetParam(h, AACENC_AOT, 39);
    aacEncoder_SetParam(h, AACENC_SBR_MODE, 0);
    aacEncoder_SetParam(h, AACENC_SAMPLERATE, 44100);
    aacEncoder_SetParam(h, AACENC_CHANNELMODE, MODE_2);
    aacEncoder_SetParam(h, AACENC_GRANULE_LENGTH, 480);
    aacEncoder_SetParam(h, AACENC_BITRATE, atoi(argv[3]));
    aacEncoder_SetParam(h, AACENC_TRANSMUX, TT_MP4_RAW);
    aacEncoder_SetParam(h, AACENC_AFTERBURNER, argc > 4 ? atoi(argv[4]) : 1);
    if (aacEncEncode(h, NULL, NULL, NULL, NULL) != AACENC_OK) return 3;
    AACENC_InfoStruct info; aacEncInfo(h, &info);
    fprintf(stderr, "ASC:"); for (unsigned i = 0; i < info.confSize; i++) fprintf(stderr, " %02x", info.confBuf[i]);
    fprintf(stderr, " frame=%u\n", info.frameLength);
    short pcm[480 * 2]; unsigned char obuf[4096]; int frames = 0;
    for (;;) {
        size_t n = fread(pcm, 4, 480, in);
        AACENC_BufDesc ib = {0}, ob = {0}; AACENC_InArgs ia = {0}; AACENC_OutArgs oa = {0};
        void *ip = pcm, *op = obuf; int iid = IN_AUDIO_DATA, oid = OUT_BITSTREAM_DATA;
        int isz = n * 4, osz = sizeof obuf, iel = 2, oel = 1;
        ib.numBufs = 1; ib.bufs = &ip; ib.bufferIdentifiers = &iid; ib.bufSizes = &isz; ib.bufElSizes = &iel;
        ob.numBufs = 1; ob.bufs = &op; ob.bufferIdentifiers = &oid; ob.bufSizes = &osz; ob.bufElSizes = &oel;
        ia.numInSamples = n ? n * 2 : -1;
        AACENC_ERROR e = aacEncEncode(h, n ? &ib : NULL, &ob, &ia, &oa);
        if (e == AACENC_ENCODE_EOF) break;
        if (e != AACENC_OK) { fprintf(stderr, "err %x\n", e); return 4; }
        if (oa.numOutBytes) {
            unsigned char l[2] = { oa.numOutBytes >> 8, oa.numOutBytes & 255 };
            fwrite(l, 1, 2, out); fwrite(obuf, 1, oa.numOutBytes, out); frames++;
        }
        if (!n && !oa.numOutBytes) break;
    }
    fprintf(stderr, "frames=%d\n", frames);
    fclose(out); return 0;
}
