# Таблицы декодера из FFmpeg: python3 gen_tables.py путь/к/FFmpeg ../src/eld/tables.rs
import re, sys
src = open(sys.argv[1] + '/libavcodec/aactab.c').read()
def arr(name):
    m = re.search(r'\b' + re.escape(name) + r'\)?\s*\[[^\]]*\]\s*=\s*\{(.*?)\};', src, re.S)
    body = re.sub(r'/\*.*?\*/', '', m.group(1), flags=re.S)
    body = re.sub(r'//[^\n]*', '', body)
    return [x.strip() for x in body.split(',') if x.strip()]
out = []
out.append('''//! Таблицы декодера AAC-ELD, перенесены из FFmpeg (libavcodec/aactab.c, LGPL-2.1+).
//! Сгенерировано скриптом testdata/gen_tables.py из FFmpeg 09108af8f40dcf63a8ce8a0cba87c1a65a7c0931. Не править руками.
#![allow(clippy::unreadable_literal, clippy::excessive_precision)]
''')
def emit(rust_name, ty, vals, per=12):
    out.append(f'pub const {rust_name}: [{ty}; {len(vals)}] = [')
    for i in range(0, len(vals), per):
        out.append('    ' + ', '.join(vals[i:i+per]) + ',')
    out.append('];\n')
emit('SCALEFACTOR_CODE', 'u32', arr('ff_aac_scalefactor_code'))
emit('SCALEFACTOR_BITS', 'u8', arr('ff_aac_scalefactor_bits'), 20)
for i in range(1, 12):
    emit(f'CODES{i}', 'u16', arr(f'codes{i}'))
    emit(f'BITS{i}', 'u8', arr(f'bits{i}'), 20)
out.append('pub const SPECTRAL: [(&[u16], &[u8]); 11] = [')
for i in range(1, 12):
    out.append(f'    (&CODES{i}, &BITS{i}),')
out.append('];\n')
emit('SWB_OFFSET_480_48', 'u16', arr('swb_offset_480_48'))
emit('SWB_OFFSET_480_32', 'u16', arr('swb_offset_480_32'))
emit('SWB_OFFSET_480_24', 'u16', arr('swb_offset_480_24'))
for n in ['tns_tmp2_map_0_3','tns_tmp2_map_0_4','tns_tmp2_map_1_3','tns_tmp2_map_1_4']:
    emit(n.upper(), 'f32', [v if '.' in v else v + '.0' for v in arr(n)], 8)
w = arr('ff_aac_eld_window_480')
emit('ELD_WINDOW_480', 'f32', w, 8)
open(sys.argv[2], 'w').write('\n'.join(out))
print(len(w), [len(arr(f'codes{i}')) for i in range(1,12)])
