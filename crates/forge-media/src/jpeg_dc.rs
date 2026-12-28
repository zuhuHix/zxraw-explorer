//! Ultra-fast 1/8-scale DC-only decoder for baseline sequential (SOF0) JPEGs.
//!
//! When generating a thumbnail whose target long edge is at most 1/8 of the JPEG's native
//! resolution (e.g., 256 px or 512 px from a 6000×4000 24 MP photo), each 8×8 DCT block maps
//! to a single pixel equal to the block's exact 8×8 area average (`DC * Q[0] / 8 + 128`).
//!
//! Unlike full-block decoders (including `libjpeg-turbo` at 1/8 scale), this path never
//! allocates a `[i16; 64]` coefficient block, never sign-extends or scatters AC coefficients,
//! and skips AC symbols using a 10-bit combined `(code_len + ssss)` L1 lookup table fed by a
//! branchless 4-byte SWAR `0xFF`-free bit reservoir.
//!
//! Any JPEG outside the common baseline YCbCr / Grayscale subset (progressive SOF2, CMYK,
//! multi-scan, 12-bit, non-standard sampling, or malformed streams) returns `None` so the
//! caller falls back cleanly to `libturbojpeg` / `zune-jpeg` / `image`.

use image::RgbaImage;

const LUT_BITS: u32 = 11;
const LUT_SIZE: usize = 1 << LUT_BITS;

/// Combined Huffman + value-bits lookup entry for AC skipping.
/// `total_bits == 0` marks a slow-path code (>10 bits) or invalid symbol.
/// `k_inc == 0` (with `total_bits > 0`) marks EOB (`0x00`).
#[derive(Clone, Copy, Default)]
struct AcSkipEntry {
    total_bits: u8,
    k_inc: u8,
}

#[derive(Clone, Copy, Default)]
struct DcLutEntry {
    code_len: u8,
    ssss: u8,
}

struct HuffTable {
    maxcode: [i32; 17],
    valoffset: [i32; 17],
    values: Vec<u8>,
    dc_lut: Box<[DcLutEntry; LUT_SIZE]>,
    ac_lut: Box<[AcSkipEntry; LUT_SIZE]>,
}

impl HuffTable {
    fn build(bits: &[u8; 16], values: Vec<u8>) -> Option<Self> {
        let total: usize = bits.iter().map(|&b| b as usize).sum();
        if total != values.len() || total > 256 {
            return None;
        }
        let mut maxcode = [-1i32; 17];
        let mut valoffset = [0i32; 17];
        let mut dc_lut = Box::new([DcLutEntry::default(); LUT_SIZE]);
        let mut ac_lut = Box::new([AcSkipEntry::default(); LUT_SIZE]);

        let mut code: i32 = 0;
        let mut idx: usize = 0;
        for len in 1..=16usize {
            let count = bits[len - 1] as usize;
            let max_for_len = 1i32 << len;
            if code.checked_add(count as i32).is_none_or(|c| c > max_for_len) {
                return None;
            }
            if count > 0 {
                valoffset[len] = idx as i32 - code;
                for _ in 0..count {
                    let sym = values[idx];
                    if len <= LUT_BITS as usize {
                        let shift = LUT_BITS as usize - len;
                        let start = (code as usize) << shift;
                        let end = start.checked_add(1usize << shift)?;
                        if start >= LUT_SIZE || end > LUT_SIZE {
                            return None;
                        }
                        let dc_entry = DcLutEntry {
                            code_len: len as u8,
                            ssss: sym,
                        };
                        let ac_entry = if sym == 0x00 {
                            AcSkipEntry {
                                total_bits: len as u8,
                                k_inc: 0,
                            }
                        } else if sym == 0xF0 {
                            AcSkipEntry {
                                total_bits: len as u8,
                                k_inc: 16,
                            }
                        } else {
                            let run = sym >> 4;
                            let ssss = sym & 0x0F;
                            if ssss == 0 || ssss > 10 {
                                AcSkipEntry::default()
                            } else {
                                AcSkipEntry {
                                    total_bits: (len as u8) + ssss,
                                    k_inc: run + 1,
                                }
                            }
                        };
                        for slot in start..end {
                            dc_lut[slot] = dc_entry;
                            ac_lut[slot] = ac_entry;
                        }
                    }
                    code += 1;
                    idx += 1;
                }
                maxcode[len] = code - 1;
            }
            code <<= 1;
        }
        Some(Self {
            maxcode,
            valoffset,
            values,
            dc_lut,
            ac_lut,
        })
    }

    #[inline]
    fn decode_slow(&self, br: &mut BitReader<'_>) -> Option<u8> {
        if br.nbits < 16 {
            br.refill_slow();
            if br.nbits == 0 {
                return None;
            }
        }
        for len in 1..=16usize {
            if br.nbits < len as u32 {
                br.refill_slow();
                if br.nbits < len as u32 {
                    return None;
                }
            }
            let code = (br.bits >> (64 - len)) as i32;
            if code <= self.maxcode[len] {
                br.bits <<= len;
                br.nbits -= len as u32;
                let idx = (code + self.valoffset[len]) as usize;
                return self.values.get(idx).copied();
            }
        }
        None
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bits: u64,
    nbits: u32,
    hit_marker: bool,
}

impl<'a> BitReader<'a> {
    #[inline]
    fn new(data: &'a [u8], pos: usize) -> Self {
        let mut br = Self {
            data,
            pos,
            bits: 0,
            nbits: 0,
            hit_marker: false,
        };
        br.refill();
        br
    }

    /// Ensures `nbits >= 32` (whenever at least 4 unstuffed bytes remain) using a 4-byte SWAR
    /// check for `0xFF`.
    #[inline(always)]
    fn refill(&mut self) {
        if self.nbits <= 32 && self.pos + 4 <= self.data.len() && !self.hit_marker {
            let p = self.pos;
            let w = u32::from_be_bytes([
                self.data[p],
                self.data[p + 1],
                self.data[p + 2],
                self.data[p + 3],
            ]);
            if (!w).wrapping_sub(0x0101_0101) & w & 0x8080_8080 == 0 {
                self.bits |= (w as u64) << (32 - self.nbits);
                self.nbits += 32;
                self.pos = p + 4;
                return;
            }
        }
        self.refill_slow();
    }

    #[cold]
    fn refill_slow(&mut self) {
        while self.nbits <= 56 && self.pos < self.data.len() && !self.hit_marker {
            let b = self.data[self.pos];
            self.pos += 1;
            if b == 0xFF {
                if self.pos >= self.data.len() {
                    self.hit_marker = true;
                    break;
                }
                let next = self.data[self.pos];
                if next == 0x00 {
                    // Stuffed literal 0xFF byte.
                    self.pos += 1;
                    self.bits |= 0xFFu64 << (56 - self.nbits);
                    self.nbits += 8;
                } else {
                    // Marker encountered: leave pos at 0xFF so restart/EOI handling sees it.
                    self.pos -= 1;
                    self.hit_marker = true;
                    break;
                }
            } else {
                self.bits |= (b as u64) << (56 - self.nbits);
                self.nbits += 8;
            }
        }
    }

    #[inline(always)]
    fn decode_dc(&mut self, table: &HuffTable) -> Option<i32> {
        if self.nbits < 32 {
            self.refill();
        }
        let e = table.dc_lut[(self.bits >> (64 - LUT_BITS)) as usize];
        let ssss = if e.code_len != 0 && self.nbits >= e.code_len as u32 {
            self.bits <<= e.code_len;
            self.nbits -= e.code_len as u32;
            e.ssss
        } else {
            table.decode_slow(self)?
        };
        if ssss == 0 {
            return Some(0);
        }
        if ssss > 11 {
            return None;
        }
        let n = ssss as u32;
        if self.nbits < n {
            self.refill_slow();
            if self.nbits < n {
                return None;
            }
        }
        let raw = (self.bits >> (64 - n)) as i32;
        self.bits <<= n;
        self.nbits -= n;
        let half = 1i32 << (n - 1);
        Some(if raw < half {
            raw - ((1i32 << n) - 1)
        } else {
            raw
        })
    }

    #[inline(always)]
    fn skip_ac(&mut self, table: &HuffTable) -> Option<()> {
        let data = self.data;
        let data_len = data.len();
        let ac_lut = &*table.ac_lut;
        let mut bits = self.bits;
        let mut nbits = self.nbits;
        let mut pos = self.pos;
        let mut k = 1usize;

        while k < 64 {
            if nbits < 24 {
                if pos + 4 <= data_len && !self.hit_marker {
                    let w = u32::from_be_bytes([
                        data[pos],
                        data[pos + 1],
                        data[pos + 2],
                        data[pos + 3],
                    ]);
                    if (!w).wrapping_sub(0x0101_0101) & w & 0x8080_8080 == 0 {
                        bits |= (w as u64) << (32 - nbits);
                        nbits += 32;
                        pos += 4;
                    } else {
                        self.bits = bits;
                        self.nbits = nbits;
                        self.pos = pos;
                        self.refill_slow();
                        bits = self.bits;
                        nbits = self.nbits;
                        pos = self.pos;
                    }
                } else {
                    self.bits = bits;
                    self.nbits = nbits;
                    self.pos = pos;
                    self.refill_slow();
                    bits = self.bits;
                    nbits = self.nbits;
                    pos = self.pos;
                }
            }
            let e = ac_lut[(bits >> (64 - LUT_BITS)) as usize];
            if e.total_bits != 0 && nbits >= e.total_bits as u32 {
                bits <<= e.total_bits;
                nbits -= e.total_bits as u32;
                if e.k_inc == 0 {
                    self.bits = bits;
                    self.nbits = nbits;
                    self.pos = pos;
                    return Some(());
                }
                k += e.k_inc as usize;
            } else {
                self.bits = bits;
                self.nbits = nbits;
                self.pos = pos;
                let sym = table.decode_slow(self)?;
                if sym == 0x00 {
                    return Some(());
                }
                if sym == 0xF0 {
                    k += 16;
                } else {
                    let run = (sym >> 4) as usize;
                    let ssss = (sym & 0x0F) as u32;
                    if ssss == 0 || ssss > 10 {
                        return None;
                    }
                    if self.nbits < ssss {
                        self.refill_slow();
                        if self.nbits < ssss {
                            return None;
                        }
                    }
                    self.bits <<= ssss;
                    self.nbits -= ssss;
                    k += run + 1;
                }
                bits = self.bits;
                nbits = self.nbits;
                pos = self.pos;
            }
        }
        self.bits = bits;
        self.nbits = nbits;
        self.pos = pos;
        (k == 64).then_some(())
    }

    /// Consumes a JPEG restart marker (`0xFF 0xD0..=0xD7`) and resets the bit buffer.
    fn consume_restart(&mut self, expected_rst: u8) -> Option<()> {
        self.bits = 0;
        self.nbits = 0;
        self.hit_marker = false;
        while self.pos < self.data.len() && self.data[self.pos] == 0xFF {
            self.pos += 1;
            if self.pos < self.data.len() && self.data[self.pos] == 0xFF {
                continue;
            }
            if self.pos >= self.data.len() {
                return None;
            }
            let m = self.data[self.pos];
            self.pos += 1;
            if m == 0xD0 + (expected_rst & 7) {
                self.refill();
                return Some(());
            }
            return None;
        }
        None
    }
}

#[derive(Clone, Copy, Default)]
struct Component {
    id: u8,
    h: u8,
    v: u8,
    qt: u8,
    dc_tbl: u8,
    ac_tbl: u8,
}

#[inline]
fn be16(d: &[u8], o: usize) -> Option<u16> {
    d.get(o..o.checked_add(2)?)
        .map(|b| u16::from_be_bytes([b[0], b[1]]))
}

#[inline(always)]
fn clamp_u8_i64(v: i64) -> u8 {
    v.clamp(0, 255) as u8
}

#[inline(always)]
fn ycbcr_to_rgba(y_dc: i32, cb_dc: i32, cr_dc: i32, qy: i32, qcb: i32, qcr: i32) -> [u8; 4] {
    let y = ((i64::from(y_dc) * i64::from(qy) + 4) >> 3) + 128;
    let cb = (i64::from(cb_dc) * i64::from(qcb) + 4) >> 3;
    let cr = (i64::from(cr_dc) * i64::from(qcr) + 4) >> 3;
    let r = clamp_u8_i64(y + ((91_881 * cr + 32_768) >> 16));
    let g = clamp_u8_i64(y - ((22_554 * cb + 46_802 * cr + 32_768) >> 16));
    let b = clamp_u8_i64(y + ((116_130 * cb + 32_768) >> 16));
    [r, g, b, 255]
}

/// Attempts a 1/8-scale DC-only decode of a baseline sequential (SOF0) JPEG into an
/// `RgbaImage` of size `ceil(width / 8) × ceil(height / 8)`.
///
/// Returns `None` if the JPEG is not a supported baseline YCbCr/Grayscale image or if any
/// decoding error occurs (caller should fall back to a general decoder).
pub(crate) fn decode_dc_eighth(bytes: &[u8]) -> Option<(RgbaImage, u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut pos = 2usize;
    let mut q_dc = [0i32; 4];
    let mut q_present = [false; 4];
    let mut dc_tables: [Option<HuffTable>; 4] = [None, None, None, None];
    let mut ac_tables: [Option<HuffTable>; 4] = [None, None, None, None];
    let mut restart_interval: u32 = 0;
    let mut width: u32 = 0;
    let mut height: u32 = 0;
    let mut comps = [Component::default(); 3];
    let mut ncomp: usize = 0;
    let mut has_sof0 = false;
    let mut adobe_transform: Option<u8> = None;

    for _ in 0..1024 {
        if *bytes.get(pos)? != 0xFF {
            return None;
        }
        while *bytes.get(pos)? == 0xFF {
            pos += 1;
        }
        let marker = *bytes.get(pos)?;
        pos += 1;
        match marker {
            0xD8 | 0x01 | 0xD0..=0xD7 => continue,
            0xD9 => return None,
            0xDA => {
                // SOS
                if !has_sof0 {
                    return None;
                }
                let seg_len = be16(bytes, pos)? as usize;
                let seg_end = pos.checked_add(seg_len)?;
                if seg_len < 6 || seg_end > bytes.len() {
                    return None;
                }
                let ns = *bytes.get(pos + 2)? as usize;
                if ns != ncomp || seg_len != 6 + 2 * ns {
                    return None;
                }
                let mut scan_order = [0usize; 3];
                for s in 0..ns {
                    let cs = *bytes.get(pos + 3 + 2 * s)?;
                    let td_ta = *bytes.get(pos + 4 + 2 * s)?;
                    let ci = (0..ncomp).find(|&i| comps[i].id == cs)?;
                    let td = td_ta >> 4;
                    let ta = td_ta & 0x0F;
                    if td > 3 || ta > 3 {
                        return None;
                    }
                    comps[ci].dc_tbl = td;
                    comps[ci].ac_tbl = ta;
                    scan_order[s] = ci;
                }
                let ss = *bytes.get(pos + 3 + 2 * ns)?;
                let se = *bytes.get(pos + 4 + 2 * ns)?;
                let ahal = *bytes.get(pos + 5 + 2 * ns)?;
                if ss != 0 || se != 63 || ahal != 0 {
                    return None;
                }
                // Check standard component order (0, 1, 2) and YCbCr colorspace.
                if ncomp == 3 {
                    if scan_order != [0, 1, 2] {
                        return None;
                    }
                    if let Some(t) = adobe_transform {
                        // Adobe APP14 transform 1 = YCbCr; 0 = RGB (skip).
                        if t != 1 {
                            return None;
                        }
                    } else if comps[0].id == b'R' && comps[1].id == b'G' && comps[2].id == b'B' {
                        return None;
                    }
                }
                return decode_scan(
                    bytes,
                    seg_end,
                    width,
                    height,
                    &comps[..ncomp],
                    &q_dc,
                    &q_present,
                    &dc_tables,
                    &ac_tables,
                    restart_interval,
                );
            }
            _ => {}
        }

        let seg_len = be16(bytes, pos)? as usize;
        if seg_len < 2 {
            return None;
        }
        let seg_end = pos.checked_add(seg_len)?;
        if seg_end > bytes.len() {
            return None;
        }
        let seg = &bytes[pos + 2..seg_end];

        match marker {
            0xC0 => {
                // SOF0: Baseline DCT
                if seg.len() < 6 {
                    return None;
                }
                let prec = seg[0];
                height = be16(seg, 1)? as u32;
                width = be16(seg, 3)? as u32;
                ncomp = seg[5] as usize;
                if prec != 8 || width == 0 || height == 0 || !matches!(ncomp, 1 | 3) {
                    return None;
                }
                if seg.len() != 6 + 3 * ncomp {
                    return None;
                }
                for i in 0..ncomp {
                    let id = seg[6 + 3 * i];
                    let hv = seg[7 + 3 * i];
                    let qt = seg[8 + 3 * i];
                    let h = hv >> 4;
                    let v = hv & 0x0F;
                    if h == 0 || v == 0 || qt > 3 {
                        return None;
                    }
                    comps[i] = Component {
                        id,
                        h,
                        v,
                        qt,
                        dc_tbl: 0,
                        ac_tbl: 0,
                    };
                }
                has_sof0 = true;
            }
            0xC1..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => {
                // Non-baseline SOF (progressive, lossless, arithmetic, etc.) -> fallback.
                return None;
            }
            0xDB => {
                // DQT (baseline 8-bit requires pq == 0)
                let mut o = 0usize;
                while o < seg.len() {
                    let pq_tq = seg[o];
                    o += 1;
                    let pq = pq_tq >> 4;
                    let tq = (pq_tq & 0x0F) as usize;
                    if tq > 3 || pq != 0 || o + 64 > seg.len() {
                        return None;
                    }
                    q_dc[tq] = seg[o] as i32;
                    o += 64;
                    q_present[tq] = true;
                }
            }
            0xC4 => {
                // DHT
                let mut o = 0usize;
                while o < seg.len() {
                    let tc_th = seg[o];
                    o += 1;
                    let tc = tc_th >> 4;
                    let th = (tc_th & 0x0F) as usize;
                    if tc > 1 || th > 3 || o + 16 > seg.len() {
                        return None;
                    }
                    let mut counts = [0u8; 16];
                    counts.copy_from_slice(&seg[o..o + 16]);
                    o += 16;
                    let nvals: usize = counts.iter().map(|&c| c as usize).sum();
                    if o + nvals > seg.len() {
                        return None;
                    }
                    let vals = seg[o..o + nvals].to_vec();
                    o += nvals;
                    let tbl = HuffTable::build(&counts, vals)?;
                    if tc == 0 {
                        dc_tables[th] = Some(tbl);
                    } else {
                        ac_tables[th] = Some(tbl);
                    }
                }
            }
            0xDD => {
                // DRI
                if seg.len() != 2 {
                    return None;
                }
                restart_interval = be16(seg, 0)? as u32;
            }
            0xEE => {
                // Adobe APP14
                if seg.len() >= 12 && &seg[..5] == b"Adobe" {
                    adobe_transform = Some(seg[11]);
                }
            }
            _ => {}
        }
        pos = seg_end;
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn decode_scan(
    bytes: &[u8],
    scan_start: usize,
    width: u32,
    height: u32,
    comps: &[Component],
    q_dc: &[i32; 4],
    q_present: &[bool; 4],
    dc_tables: &[Option<HuffTable>; 4],
    ac_tables: &[Option<HuffTable>; 4],
    restart_interval: u32,
) -> Option<(RgbaImage, u32, u32)> {
    for c in comps {
        if !q_present[c.qt as usize] {
            return None;
        }
        dc_tables[c.dc_tbl as usize].as_ref()?;
        ac_tables[c.ac_tbl as usize].as_ref()?;
    }

    let out_w = width.div_ceil(8);
    let out_h = height.div_ceil(8);
    let mut out = vec![0u8; (out_w as usize).checked_mul(out_h as usize)?.checked_mul(4)?];
    let mut br = BitReader::new(bytes, scan_start);

    if comps.len() == 1 {
        let c = comps[0];
        let qy = q_dc[c.qt as usize];
        let dc_t = dc_tables[c.dc_tbl as usize].as_ref()?;
        let ac_t = ac_tables[c.ac_tbl as usize].as_ref()?;
        let mut pred = 0i32;
        let mut mcu_in_rst = 0u32;
        let mut rst_idx = 0u8;
        let total_mcus = (out_w as u64) * (out_h as u64);
        for mcu in 0..total_mcus {
            let diff = br.decode_dc(dc_t)?;
            pred = pred.checked_add(diff)?;
            br.skip_ac(ac_t)?;
            let v = clamp_u8_i64(((i64::from(pred) * i64::from(qy) + 4) >> 3) + 128);
            let o = (mcu as usize) * 4;
            out[o..o + 4].copy_from_slice(&[v, v, v, 255]);
            if restart_interval > 0 {
                mcu_in_rst += 1;
                if mcu_in_rst == restart_interval && mcu + 1 < total_mcus {
                    br.consume_restart(rst_idx)?;
                    rst_idx = rst_idx.wrapping_add(1);
                    mcu_in_rst = 0;
                    pred = 0;
                }
            }
        }
        return RgbaImage::from_raw(out_w, out_h, out).map(|img| (img, width, height));
    }

    // 3-component YCbCr: support 4:4:4 (1x1), 4:2:2 (2x1), 4:4:0 (1x2), 4:2:0 (2x2).
    let (cy, ccb, ccr) = (comps[0], comps[1], comps[2]);
    if ccb.h != 1 || ccb.v != 1 || ccr.h != 1 || ccr.v != 1 {
        return None;
    }
    let (hy, vy) = (cy.h as u32, cy.v as u32);
    if !matches!((hy, vy), (1, 1) | (2, 1) | (1, 2) | (2, 2)) {
        return None;
    }

    let qy = q_dc[cy.qt as usize];
    let qcb = q_dc[ccb.qt as usize];
    let qcr = q_dc[ccr.qt as usize];
    let y_dc_t = dc_tables[cy.dc_tbl as usize].as_ref()?;
    let y_ac_t = ac_tables[cy.ac_tbl as usize].as_ref()?;
    let cb_dc_t = dc_tables[ccb.dc_tbl as usize].as_ref()?;
    let cb_ac_t = ac_tables[ccb.ac_tbl as usize].as_ref()?;
    let cr_dc_t = dc_tables[ccr.dc_tbl as usize].as_ref()?;
    let cr_ac_t = ac_tables[ccr.ac_tbl as usize].as_ref()?;

    let mcus_x = out_w.div_ceil(hy);
    let mcus_y = out_h.div_ceil(vy);
    let total_mcus = (mcus_x as u64) * (mcus_y as u64);

    let mut pred_y = 0i32;
    let mut pred_cb = 0i32;
    let mut pred_cr = 0i32;
    let mut mcu_done = 0u64;
    let mut mcu_in_rst = 0u32;
    let mut rst_idx = 0u8;
    let row_stride = (out_w as usize) * 4;

    match (hy, vy) {
        (1, 1) => {
            for my in 0..mcus_y as usize {
                let row = &mut out[my * row_stride..(my + 1) * row_stride];
                for mx in 0..mcus_x as usize {
                    pred_y = pred_y.checked_add(br.decode_dc(y_dc_t)?)?;
                    br.skip_ac(y_ac_t)?;
                    pred_cb = pred_cb.checked_add(br.decode_dc(cb_dc_t)?)?;
                    br.skip_ac(cb_ac_t)?;
                    pred_cr = pred_cr.checked_add(br.decode_dc(cr_dc_t)?)?;
                    br.skip_ac(cr_ac_t)?;
                    let px = ycbcr_to_rgba(pred_y, pred_cb, pred_cr, qy, qcb, qcr);
                    let o = mx * 4;
                    row[o..o + 4].copy_from_slice(&px);
                    mcu_done += 1;
                    if restart_interval > 0 {
                        mcu_in_rst += 1;
                        if mcu_in_rst == restart_interval && mcu_done < total_mcus {
                            br.consume_restart(rst_idx)?;
                            rst_idx = rst_idx.wrapping_add(1);
                            mcu_in_rst = 0;
                            pred_y = 0;
                            pred_cb = 0;
                            pred_cr = 0;
                        }
                    }
                }
            }
        }
        (2, 2) => {
            for my in 0..mcus_y {
                let y0 = (my * 2) as usize;
                let y1 = y0 + 1;
                for mx in 0..mcus_x {
                    let x0 = (mx * 2) as usize;
                    let x1 = x0 + 1;
                    pred_y = pred_y.checked_add(br.decode_dc(y_dc_t)?)?;
                    let y00 = pred_y;
                    br.skip_ac(y_ac_t)?;
                    pred_y = pred_y.checked_add(br.decode_dc(y_dc_t)?)?;
                    let y10 = pred_y;
                    br.skip_ac(y_ac_t)?;
                    pred_y = pred_y.checked_add(br.decode_dc(y_dc_t)?)?;
                    let y01 = pred_y;
                    br.skip_ac(y_ac_t)?;
                    pred_y = pred_y.checked_add(br.decode_dc(y_dc_t)?)?;
                    let y11 = pred_y;
                    br.skip_ac(y_ac_t)?;
                    pred_cb = pred_cb.checked_add(br.decode_dc(cb_dc_t)?)?;
                    br.skip_ac(cb_ac_t)?;
                    pred_cr = pred_cr.checked_add(br.decode_dc(cr_dc_t)?)?;
                    br.skip_ac(cr_ac_t)?;

                    let r0 = y0 * row_stride;
                    out[r0 + x0 * 4..r0 + x0 * 4 + 4]
                        .copy_from_slice(&ycbcr_to_rgba(y00, pred_cb, pred_cr, qy, qcb, qcr));
                    if x1 < out_w as usize {
                        out[r0 + x1 * 4..r0 + x1 * 4 + 4]
                            .copy_from_slice(&ycbcr_to_rgba(y10, pred_cb, pred_cr, qy, qcb, qcr));
                    }
                    if y1 < out_h as usize {
                        let r1 = y1 * row_stride;
                        out[r1 + x0 * 4..r1 + x0 * 4 + 4]
                            .copy_from_slice(&ycbcr_to_rgba(y01, pred_cb, pred_cr, qy, qcb, qcr));
                        if x1 < out_w as usize {
                            out[r1 + x1 * 4..r1 + x1 * 4 + 4].copy_from_slice(&ycbcr_to_rgba(
                                y11, pred_cb, pred_cr, qy, qcb, qcr,
                            ));
                        }
                    }

                    mcu_done += 1;
                    if restart_interval > 0 {
                        mcu_in_rst += 1;
                        if mcu_in_rst == restart_interval && mcu_done < total_mcus {
                            br.consume_restart(rst_idx)?;
                            rst_idx = rst_idx.wrapping_add(1);
                            mcu_in_rst = 0;
                            pred_y = 0;
                            pred_cb = 0;
                            pred_cr = 0;
                        }
                    }
                }
            }
        }
        (2, 1) => {
            for my in 0..mcus_y as usize {
                let r0 = my * row_stride;
                for mx in 0..mcus_x {
                    let x0 = (mx * 2) as usize;
                    let x1 = x0 + 1;
                    pred_y = pred_y.checked_add(br.decode_dc(y_dc_t)?)?;
                    let y00 = pred_y;
                    br.skip_ac(y_ac_t)?;
                    pred_y = pred_y.checked_add(br.decode_dc(y_dc_t)?)?;
                    let y10 = pred_y;
                    br.skip_ac(y_ac_t)?;
                    pred_cb = pred_cb.checked_add(br.decode_dc(cb_dc_t)?)?;
                    br.skip_ac(cb_ac_t)?;
                    pred_cr = pred_cr.checked_add(br.decode_dc(cr_dc_t)?)?;
                    br.skip_ac(cr_ac_t)?;

                    out[r0 + x0 * 4..r0 + x0 * 4 + 4]
                        .copy_from_slice(&ycbcr_to_rgba(y00, pred_cb, pred_cr, qy, qcb, qcr));
                    if x1 < out_w as usize {
                        out[r0 + x1 * 4..r0 + x1 * 4 + 4]
                            .copy_from_slice(&ycbcr_to_rgba(y10, pred_cb, pred_cr, qy, qcb, qcr));
                    }

                    mcu_done += 1;
                    if restart_interval > 0 {
                        mcu_in_rst += 1;
                        if mcu_in_rst == restart_interval && mcu_done < total_mcus {
                            br.consume_restart(rst_idx)?;
                            rst_idx = rst_idx.wrapping_add(1);
                            mcu_in_rst = 0;
                            pred_y = 0;
                            pred_cb = 0;
                            pred_cr = 0;
                        }
                    }
                }
            }
        }
        (1, 2) => {
            for my in 0..mcus_y {
                let y0 = (my * 2) as usize;
                let y1 = y0 + 1;
                for mx in 0..mcus_x as usize {
                    pred_y = pred_y.checked_add(br.decode_dc(y_dc_t)?)?;
                    let y00 = pred_y;
                    br.skip_ac(y_ac_t)?;
                    pred_y = pred_y.checked_add(br.decode_dc(y_dc_t)?)?;
                    let y01 = pred_y;
                    br.skip_ac(y_ac_t)?;
                    pred_cb = pred_cb.checked_add(br.decode_dc(cb_dc_t)?)?;
                    br.skip_ac(cb_ac_t)?;
                    pred_cr = pred_cr.checked_add(br.decode_dc(cr_dc_t)?)?;
                    br.skip_ac(cr_ac_t)?;

                    let r0 = y0 * row_stride;
                    out[r0 + mx * 4..r0 + mx * 4 + 4]
                        .copy_from_slice(&ycbcr_to_rgba(y00, pred_cb, pred_cr, qy, qcb, qcr));
                    if y1 < out_h as usize {
                        let r1 = y1 * row_stride;
                        out[r1 + mx * 4..r1 + mx * 4 + 4]
                            .copy_from_slice(&ycbcr_to_rgba(y01, pred_cb, pred_cr, qy, qcb, qcr));
                    }

                    mcu_done += 1;
                    if restart_interval > 0 {
                        mcu_in_rst += 1;
                        if mcu_in_rst == restart_interval && mcu_done < total_mcus {
                            br.consume_restart(rst_idx)?;
                            rst_idx = rst_idx.wrapping_add(1);
                            mcu_in_rst = 0;
                            pred_y = 0;
                            pred_cb = 0;
                            pred_cr = 0;
                        }
                    }
                }
            }
        }
        _ => return None,
    }

    RgbaImage::from_raw(out_w, out_h, out).map(|img| (img, width, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dc_eighth_matches_color_and_dimensions() {
        let img = image::RgbImage::from_pixel(640, 400, image::Rgb([40, 140, 210]));
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
            .encode(img.as_raw(), 640, 400, image::ExtendedColorType::Rgb8)
            .unwrap();
        let (out, w, h) = decode_dc_eighth(&jpeg).expect("baseline JPEG decoded");
        assert_eq!((w, h), (640, 400));
        assert_eq!(out.dimensions(), (80, 50));
        let p = out.get_pixel(40, 25).0;
        assert!(
            (p[0] as i32 - 40).abs() <= 4
                && (p[1] as i32 - 140).abs() <= 4
                && (p[2] as i32 - 210).abs() <= 4
                && p[3] == 255,
            "got {p:?}"
        );
    }

    #[test]
    fn dc_eighth_handles_grayscale_and_rejects_truncated() {
        let img = image::GrayImage::from_pixel(320, 240, image::Luma([175]));
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
            .encode(img.as_raw(), 320, 240, image::ExtendedColorType::L8)
            .unwrap();
        let (out, w, h) = decode_dc_eighth(&jpeg).expect("grayscale JPEG decoded");
        assert_eq!((w, h), (320, 240));
        assert_eq!(out.dimensions(), (40, 30));
        let p = out.get_pixel(20, 15).0;
        assert!((p[0] as i32 - 175).abs() <= 4 && p[0] == p[1] && p[1] == p[2] && p[3] == 255);

        assert!(decode_dc_eighth(&jpeg[..jpeg.len() / 2]).is_none());
        assert!(decode_dc_eighth(b"not a jpeg").is_none());
    }

    #[test]
    fn oversubscribed_dht_returns_none_without_panicking() {
        // Three 1-bit codes violate Kraft's inequality (3/2 > 1).
        let mut bits = [0u8; 16];
        bits[0] = 3;
        assert!(HuffTable::build(&bits, vec![0, 1, 2]).is_none());

        // Oversubscribed at length 11 (past 1<<11 = 2048).
        let mut bits = [0u8; 16];
        bits[0] = 1;
        bits[1] = 2; // 1/2 + 2/4 = 1.0, already full
        bits[2] = 1; // oversubscribes
        assert!(HuffTable::build(&bits, vec![0, 1, 2, 3]).is_none());
    }

    #[test]
    fn rejects_16bit_dqt_and_handles_extreme_dc_without_overflow() {
        // Minimal JPEG header with a 16-bit DQT (pq = 1, tq = 0 -> 0x10).
        let mut d = vec![0xFF, 0xD8, 0xFF, 0xDB];
        let seg_len = (2 + 1 + 128) as u16;
        d.extend_from_slice(&seg_len.to_be_bytes());
        d.push(0x10);
        d.extend_from_slice(&[0u8; 128]);
        assert!(decode_dc_eighth(&d).is_none());

        // Extreme i32 DC / quantization inputs must saturate cleanly without wrapping.
        let px = ycbcr_to_rgba(i32::MAX, i32::MIN, i32::MAX, 255, 255, 255);
        assert_eq!(px[3], 255);
        let px2 = ycbcr_to_rgba(i32::MIN, i32::MAX, i32::MIN, 255, 255, 255);
        assert_eq!(px2[3], 255);
    }

    #[test]
    fn invalid_ac_symbol_in_lut_falls_through_to_reject() {
        // Build a valid 1-symbol AC table containing invalid symbol 0x10 (run=1, ssss=0)
        // and another containing 0x0B (ssss=11 > 10 for baseline AC).
        let mut bits = [0u8; 16];
        bits[0] = 2;
        let tbl = HuffTable::build(&bits, vec![0x10, 0x0B]).unwrap();
        // Both LUT entries must stay at total_bits == 0 so skip_ac rejects them in slow path.
        assert!(tbl.ac_lut.iter().all(|e| e.total_bits == 0));
        let data = [0x00u8, 0xFF, 0xD9];
        let mut br = BitReader::new(&data, 0);
        assert!(br.skip_ac(&tbl).is_none());
    }
}
