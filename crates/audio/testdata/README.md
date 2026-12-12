# Тестовые данные AAC-ELD

`tests/data/eld-*.eld` – кадры AAC-ELD (`[u16 BE длина][кадр]`, 60 кадров по 480 отсчётов)
с той же конфигурацией, что у iPhone (`F8 E8 50 00`: 44,1 кГц, стерео, без SBR).
`tests/data/eld-*.pcm` – как их декодирует FFmpeg: s16le, стерео.

Как сделаны:

1. Звук: `ffmpeg -f lavfi -i "aevalsrc=…" -f s16le -ac 2 in.raw` (тон со сдвигом частоты,
   шум, щелчки – чтобы кодер включил TNS, PNS и M/S).
2. Кодер `enc.c` на fdk-aac (только для тестовых данных, в программу не входит):
   `enc in.raw t64000.eld 64000`.
3. Эталон `ref.py` через PyAV (декодер AAC из FFmpeg): `python3 ref.py t64000.eld t64000.f32`,
   затем первые 60 кадров переведены в s16le.

`gen_tables.py` переносит таблицы из `libavcodec/aactab.c` в `src/eld/tables.rs`.
