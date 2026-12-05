//! Regenerate `tests/fixtures/playback-errors/mp4-od-quadratic.mp4`.
//!
//! Run with `rustc scripts/generate_mp4_od_quadratic.rs -o /tmp/gen-od && /tmp/gen-od`
//! from the repository root. The fixture is a synthetic ISO BMFF file: one
//! `odsm` track with `iods` and 32 000 two-byte Object Descriptor samples.
//! The regression test only opens it; no codec or external tool is involved.
fn b(kind: &[u8;4], payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(8 + payload.len());
    v.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    v.extend_from_slice(kind);
    v.extend_from_slice(payload);
    v
}
fn full(kind: &[u8;4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut p = vec![version, ((flags>>16)&0xff) as u8, ((flags>>8)&0xff) as u8, (flags&0xff) as u8];
    p.extend_from_slice(payload);
    b(kind, &p)
}
// esds carrying a minimal canonical ES descriptor with decoder config + SL config.
fn esds_payload() -> Vec<u8> {
    // decoder config body: objectTypeIndication=1, streamType=1(6 bits)+upStream 0+reserved 1, bufferSizeDB 24, maxBitrate 32, avgBitrate 32
    let mut dc = Vec::new();
    dc.extend_from_slice(&[0x01]); // 8 bits
    // 6 bits streamType=1, 1 bit upStream=0, 1 bit reserved=1 -> 0b000001_0_1 = 0x05
    dc.push(0x05);
    dc.extend_from_slice(&[0,0,0]); // bufferSizeDB
    dc.extend_from_slice(&[0,0,0,0]); // maxBitrate
    dc.extend_from_slice(&[0,0,0,0]); // avgBitrate
    let dc_desc = [vec![0x04u8, dc.len() as u8], dc].concat();
    let sl_desc = vec![0x06u8, 0x01, 0x02];
    let mut es = Vec::new();
    es.extend_from_slice(&[0,0]); // ES_ID
    es.push(0x00); // 3 bits priority=0 + 5 bits flags=0
    es.extend_from_slice(&dc_desc);
    es.extend_from_slice(&sl_desc);
    let mut data = vec![0,0,0,0];
    data.extend_from_slice(&[0x03, es.len() as u8]);
    data.extend_from_slice(&es);
    data
}
fn entry_mp4s(esds: &[u8]) -> Vec<u8> {
    let mut payload = vec![0u8; 8];
    payload[6..8].copy_from_slice(&1u16.to_be_bytes());
    payload.extend(b(b"esds", esds));
    b(b"mp4s", &payload)
}
fn track(id: u32, handler: &[u8;4], entry: Vec<u8>, samples: u32, fixed_size: u32, delta: u32) -> Vec<u8> {
    let mut tkhd = Vec::new();
    tkhd.extend_from_slice(&0u32.to_be_bytes());
    tkhd.extend_from_slice(&0u32.to_be_bytes());
    tkhd.extend_from_slice(&id.to_be_bytes());
    tkhd.extend_from_slice(&0u32.to_be_bytes());
    tkhd.extend_from_slice(&(samples*delta).to_be_bytes());
    tkhd.extend_from_slice(&[0u8;8]);
    tkhd.extend_from_slice(&0u16.to_be_bytes());
    tkhd.extend_from_slice(&0u16.to_be_bytes());
    tkhd.extend_from_slice(&0u16.to_be_bytes());
    tkhd.extend_from_slice(&0u16.to_be_bytes());
    for v in [0x10000u32,0,0, 0,0x10000,0, 0,0,0x40000000] { tkhd.extend_from_slice(&v.to_be_bytes()); }
    tkhd.extend_from_slice(&16u32.to_be_bytes());
    tkhd.extend_from_slice(&16u32.to_be_bytes());
    let mut mdhd = Vec::new();
    mdhd.extend_from_slice(&0u32.to_be_bytes());
    mdhd.extend_from_slice(&0u32.to_be_bytes());
    mdhd.extend_from_slice(&1000u32.to_be_bytes());
    mdhd.extend_from_slice(&(samples*delta).to_be_bytes());
    mdhd.extend_from_slice(&0x55c4u16.to_be_bytes());
    mdhd.extend_from_slice(&0u16.to_be_bytes());
    let mut hdlr = Vec::new();
    hdlr.extend_from_slice(&[0u8;8]);
    hdlr.extend_from_slice(handler);
    hdlr.extend_from_slice(&[0u8;12]);
    hdlr.extend_from_slice(b"Track\0");
    let dref = full(b"dref", 0, 0, &[&1u32.to_be_bytes()[..], &b(b"url ", &[0,0,0,1])[..]].concat());
    let dinf = b(b"dinf", &dref);
    let stsd = full(b"stsd", 0, 0, &[&1u32.to_be_bytes()[..], &entry[..]].concat());
    let stts = full(b"stts", 0, 0, &[&1u32.to_be_bytes()[..], &samples.to_be_bytes()[..], &delta.to_be_bytes()[..]].concat());
    let stsc = full(b"stsc", 0, 0, &[&1u32.to_be_bytes()[..], &1u32.to_be_bytes()[..], &samples.to_be_bytes()[..], &1u32.to_be_bytes()[..]].concat());
    let mut stsz = Vec::new();
    stsz.extend_from_slice(&fixed_size.to_be_bytes());
    stsz.extend_from_slice(&samples.to_be_bytes());
    let stsz = full(b"stsz", 0, 0, &stsz);
    let make = |chunk_offset: u32| {
        let stco = full(b"stco", 0, 0, &[&1u32.to_be_bytes()[..], &chunk_offset.to_be_bytes()[..]].concat());
        let stbl = b(b"stbl", &[stsd.clone(), stts.clone(), stsc.clone(), stsz.clone(), stco].concat());
        let minf = b(b"minf", &[dinf.clone(), stbl].concat());
        let mdia = b(b"mdia", &[full(b"mdhd",0,0,&mdhd), b(b"hdlr",&hdlr), minf].concat());
        b(b"trak", &[full(b"tkhd",0,3,&tkhd), mdia].concat())
    };
    make(0)
}
fn build_od(samples: u32, delta: u32) -> Vec<u8> {
    let entry = entry_mp4s(&esds_payload());
    let od_trak = track(2, b"odsm", entry, samples, 2, delta);
    // reference the odsm track in iods so index_object_descriptors runs.
    let mut body = Vec::new();
    body.extend_from_slice(&[0x00, 0x9F]); // 10-bit id 2, url 0, reserved 31
    body.extend_from_slice(&[0x0E, 0x04, 0, 0, 0, 2]);
    let mut iods = vec![0,0,0,0];
    iods.extend_from_slice(&[0x11, body.len() as u8]);
    iods.extend_from_slice(&body);
    let iods = b(b"iods", &iods);
    let mut mvhd = Vec::new();
    mvhd.extend_from_slice(&0u32.to_be_bytes());
    mvhd.extend_from_slice(&0u32.to_be_bytes());
    mvhd.extend_from_slice(&1000u32.to_be_bytes());
    mvhd.extend_from_slice(&(samples*delta).to_be_bytes());
    mvhd.extend_from_slice(&0x00010000u32.to_be_bytes());
    mvhd.extend_from_slice(&0x0100u16.to_be_bytes());
    mvhd.extend_from_slice(&[0u8;10]);
    for v in [0x10000u32,0,0, 0,0x10000,0, 0,0,0x40000000] { mvhd.extend_from_slice(&v.to_be_bytes()); }
    mvhd.extend_from_slice(&[0u8;24]);
    mvhd.extend_from_slice(&3u32.to_be_bytes());
    let ftyp = b(b"ftyp", &[b"isom", &0u32.to_be_bytes()[..], b"isom", b"mp41"].concat());
    let moov0 = b(b"moov", &[full(b"mvhd",0,0,&mvhd), iods.clone(), od_trak.clone()].concat());
    // 2-byte AU per sample: command tag 2 with zero length.
    let mdat_payload = [0x02u8, 0x00].repeat(samples as usize);
    let mdat = b(b"mdat", &mdat_payload);
    let chunk_offset = (ftyp.len() + moov0.len() + 8) as u32;
    let moov = b(b"moov", &[full(b"mvhd",0,0,&mvhd), iods, track_with_offset(2, b"odsm", entry_mp4s(&esds_payload()), samples, 2, delta, chunk_offset)].concat());
    assert_eq!(moov.len(), moov0.len());
    [ftyp, moov, mdat].concat()
}
fn track_with_offset(id: u32, handler: &[u8;4], entry: Vec<u8>, samples: u32, fixed_size: u32, delta: u32, chunk_offset: u32) -> Vec<u8> {
    // rebuild with the real chunk offset by patching the stco value from `track`
    let mut t = track(id, handler, entry, samples, fixed_size, delta);
    // stco payload: box starts at len-... find b"stco"
    let at = t.windows(4).position(|w| w == b"stco").unwrap();
    let value_at = at + 4 + 4 + 4; // header + version/flags + count
    t[value_at..value_at+4].copy_from_slice(&chunk_offset.to_be_bytes());
    t
}
fn main() {
    // 32 000 two-byte OD samples: small enough to commit (64 KiB), large
    // enough that the old quadratic index took ~20 s in a debug build.
    let bytes = build_od(32_000, 1);
    let root = std::env::current_dir().expect("current directory");
    let path = root.join("tests/fixtures/playback-errors/mp4-od-quadratic.mp4");
    std::fs::write(&path, &bytes).expect("write OD fixture");
    println!("wrote {} ({} bytes)", path.display(), bytes.len());
}
