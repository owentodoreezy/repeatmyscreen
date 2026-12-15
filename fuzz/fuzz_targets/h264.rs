//! H.264: AVCC → Annex B, SPS/PPS (avcC), разбор SPS и заголовков срезов.
#![no_main]

use libfuzzer_sys::fuzz_target;
use stream::h264;

fuzz_target!(|data: &[u8]| {
    let mut frame = data.to_vec();
    if stream::avcc_to_annexb(&mut frame).is_ok() {
        assert_eq!(frame.len(), data.len());
    }
    let _ = h264::parse_sps(data);
    if let Ok(config) = stream::CodecConfig::parse(data) {
        let _ = config.annexb();
        let again = stream::CodecConfig::parse(&config.to_avcc());
        assert!(again.is_ok(), "свой avcC не разбирается");
        if let Ok(info) = config.sps_info() {
            let _ = info.profile_name();
            let _ = info.color.is_bt709(info.height);
            for unit in h264::split_annexb(data) {
                let _ = h264::slice_frame_num(unit, &info);
            }
        }
    }
    for unit in h264::split_annexb(data) {
        let _ = h264::is_first_slice(unit);
    }
});
