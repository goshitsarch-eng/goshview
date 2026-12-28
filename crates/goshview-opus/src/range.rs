//! RFC 6716 section 4.1 range encoder (libopus `ec_enc`).
//!
//! Range-coded symbols fill the buffer from the front and raw bits fill it
//! from the back. Running out of space sets a sticky error flag instead of
//! writing out of bounds.

const CODE_BITS: u32 = 32;
const SYM_BITS: u32 = 8;
const CODE_TOP: u32 = 1 << 31;
const CODE_BOT: u32 = CODE_TOP >> SYM_BITS;
const SYM_MAX: u32 = 255;

/// Number of bits needed to represent `v` (0 for 0).
pub(crate) fn ilog(v: u32) -> i32 {
    (u32::BITS - v.leading_zeros()) as i32
}

/// Everything but the output buffer, so a trial encoding can be forked off.
#[derive(Clone, Copy)]
struct State {
    end_offs: usize,
    end_window: u32,
    nend_bits: i32,
    nbits_total: i32,
    offs: usize,
    rng: u32,
    val: u32,
    /// Number of outstanding carry-propagating symbols.
    ext: u32,
    /// Buffered symbol awaiting a possible carry.
    rem: Option<u32>,
    error: bool,
}

pub(crate) struct RangeEncoder<'a> {
    /// The whole packet payload; its length is the storage budget.
    buf: &'a mut [u8],
    s: State,
}

impl<'a> RangeEncoder<'a> {
    pub(crate) fn new(buf: &'a mut [u8]) -> Self {
        Self {
            buf,
            s: State {
                end_offs: 0,
                end_window: 0,
                nend_bits: 0,
                nbits_total: CODE_BITS as i32 + 1,
                offs: 0,
                rng: CODE_TOP,
                val: 0,
                ext: 0,
                rem: None,
                error: false,
            },
        }
    }

    pub(crate) fn storage(&self) -> usize {
        self.buf.len()
    }

    /// Copies the encoder onto `buf` to try an alternative encoding.
    ///
    /// Raw bits are not carried over, so this is only valid before any have
    /// been written.
    pub(crate) fn fork<'b>(&self, buf: &'b mut [u8]) -> RangeEncoder<'b> {
        debug_assert_eq!(self.s.end_offs, 0);
        let n = self.s.offs.min(buf.len());
        buf[..n].copy_from_slice(&self.buf[..n]);
        RangeEncoder { buf, s: self.s }
    }

    /// Replaces this encoder's output and state with those of a fork.
    pub(crate) fn adopt(&mut self, other: &RangeEncoder<'_>) {
        let n = other.s.offs.min(self.buf.len());
        self.buf[..n].copy_from_slice(&other.buf[..n]);
        self.s = other.s;
    }

    /// The range register, which a decoder reproduces after the same symbols.
    #[cfg(test)]
    pub(crate) fn range(&self) -> u32 {
        self.s.rng
    }

    pub(crate) fn has_error(&self) -> bool {
        self.s.error
    }

    fn write_byte(&mut self, val: u32) {
        if self.s.offs + self.s.end_offs >= self.buf.len() {
            self.s.error = true;
            return;
        }
        self.buf[self.s.offs] = val as u8;
        self.s.offs += 1;
    }

    fn write_byte_at_end(&mut self, val: u32) {
        if self.s.offs + self.s.end_offs >= self.buf.len() {
            self.s.error = true;
            return;
        }
        self.s.end_offs += 1;
        let at = self.buf.len() - self.s.end_offs;
        self.buf[at] = val as u8;
    }

    fn carry_out(&mut self, c: u32) {
        if c == SYM_MAX {
            self.s.ext += 1;
            return;
        }
        let carry = c >> SYM_BITS;
        if let Some(rem) = self.s.rem {
            self.write_byte(rem + carry);
        }
        let sym = (SYM_MAX + carry) & SYM_MAX;
        while self.s.ext > 0 {
            self.write_byte(sym);
            self.s.ext -= 1;
        }
        self.s.rem = Some(c & SYM_MAX);
    }

    fn normalize(&mut self) {
        while self.s.rng <= CODE_BOT {
            self.carry_out(self.s.val >> (CODE_BITS - SYM_BITS - 1));
            self.s.val = (self.s.val << SYM_BITS) & (CODE_TOP - 1);
            self.s.rng <<= SYM_BITS;
            self.s.nbits_total += SYM_BITS as i32;
        }
    }

    /// Narrows the range to `[fl, fh)` out of `ft`, where `r = rng / ft`.
    fn update(&mut self, r: u32, fl: u32, fh: u32, ft: u32) {
        if fl > 0 {
            let low = self.s.rng.wrapping_sub(r.wrapping_mul(ft - fl));
            self.s.val = self.s.val.wrapping_add(low);
            self.s.rng = r.wrapping_mul(fh - fl);
        } else {
            self.s.rng = self.s.rng.wrapping_sub(r.wrapping_mul(ft - fh));
        }
        self.normalize();
    }

    /// Encodes a symbol covering `[fl, fh)` of a total frequency `ft`.
    pub(crate) fn encode(&mut self, fl: u32, fh: u32, ft: u32) {
        self.update(self.s.rng / ft, fl, fh, ft);
    }

    /// [`Self::encode`] with a total frequency of `1 << bits`.
    pub(crate) fn encode_bin(&mut self, fl: u32, fh: u32, bits: u32) {
        self.update(self.s.rng >> bits, fl, fh, 1 << bits);
    }

    /// Encodes one bit whose probability of being set is `1 / (1 << logp)`.
    pub(crate) fn bit_logp(&mut self, val: bool, logp: u32) {
        let s = self.s.rng >> logp;
        let r = self.s.rng - s;
        if val {
            self.s.val = self.s.val.wrapping_add(r);
        }
        self.s.rng = if val { s } else { r };
        self.normalize();
    }

    /// Encodes symbol `sym` using an inverse CDF table with `ftb` bits.
    pub(crate) fn icdf(&mut self, sym: usize, icdf: &[u8], ftb: u32) {
        let r = self.s.rng >> ftb;
        if sym > 0 {
            let above = u32::from(icdf[sym - 1]);
            let low = self.s.rng.wrapping_sub(r.wrapping_mul(above));
            self.s.val = self.s.val.wrapping_add(low);
            self.s.rng = r.wrapping_mul(above - u32::from(icdf[sym]));
        } else {
            self.s.rng = self
                .s
                .rng
                .wrapping_sub(r.wrapping_mul(u32::from(icdf[sym])));
        }
        self.normalize();
    }

    /// Appends up to 25 raw bits at the end of the packet.
    pub(crate) fn bits(&mut self, fl: u32, bits: u32) {
        if bits == 0 {
            return;
        }
        let mut window = self.s.end_window;
        let mut used = self.s.nend_bits;
        if used + bits as i32 > 32 {
            while used >= SYM_BITS as i32 {
                self.write_byte_at_end(window & SYM_MAX);
                window >>= SYM_BITS;
                used -= SYM_BITS as i32;
            }
        }
        window |= fl << used;
        used += bits as i32;
        self.s.end_window = window;
        self.s.nend_bits = used;
        self.s.nbits_total += bits as i32;
    }

    /// Encodes `fl`, uniformly distributed in `[0, ft)`.
    pub(crate) fn uint(&mut self, fl: u32, ft: u32) {
        if ft <= 1 {
            return;
        }
        let ft = ft - 1;
        let ftb = ilog(ft);
        if ftb > 8 {
            let low_bits = (ftb - 8) as u32;
            let ft1 = (ft >> low_bits) + 1;
            let fl1 = fl >> low_bits;
            self.encode(fl1, fl1 + 1, ft1);
            self.bits(fl & ((1 << low_bits) - 1), low_bits);
        } else {
            self.encode(fl, fl + 1, ft + 1);
        }
    }

    /// Bits used so far, rounded up to whole bits.
    pub(crate) fn tell(&self) -> i32 {
        self.s.nbits_total - ilog(self.s.rng)
    }

    /// Bits used so far in 1/8 bit units.
    pub(crate) fn tell_frac(&self) -> i32 {
        let nbits = (self.s.nbits_total as u32) << 3;
        let mut l = ilog(self.s.rng) as u32;
        // `rng` is kept above 2^23 by `normalize`, so `l >= 24`.
        let mut r = self.s.rng >> (l - 16);
        for _ in 0..3 {
            r = (r * r) >> 15;
            let b = r >> 16;
            l = (l << 1) | b;
            r >>= b;
        }
        nbits.wrapping_sub(l) as i32
    }

    /// Flushes the remaining state and zero-fills the unused middle of the
    /// buffer.
    pub(crate) fn done(&mut self) {
        let mut l = CODE_BITS as i32 - ilog(self.s.rng);
        let mut msk = (CODE_TOP - 1) >> l;
        let mut end = self.s.val.wrapping_add(msk) & !msk;
        if (end | msk) >= self.s.val.wrapping_add(self.s.rng) {
            l += 1;
            msk >>= 1;
            end = self.s.val.wrapping_add(msk) & !msk;
        }
        while l > 0 {
            self.carry_out(end >> (CODE_BITS - SYM_BITS - 1));
            end = (end << SYM_BITS) & (CODE_TOP - 1);
            l -= SYM_BITS as i32;
        }
        if self.s.rem.is_some() || self.s.ext > 0 {
            self.carry_out(0);
        }
        while self.s.nend_bits >= SYM_BITS as i32 {
            self.write_byte_at_end(self.s.end_window & SYM_MAX);
            self.s.end_window >>= SYM_BITS;
            self.s.nend_bits -= SYM_BITS as i32;
        }
        if self.s.error {
            return;
        }
        let storage = self.buf.len();
        let used = self.s.offs + self.s.end_offs;
        if used > storage || (used == storage && self.s.nend_bits > -l) {
            self.s.error = true;
            return;
        }
        if used < storage {
            self.buf[self.s.offs..storage - self.s.end_offs].fill(0);
        }
        if self.s.nend_bits > 0 {
            if storage > self.s.end_offs {
                self.buf[storage - self.s.end_offs - 1] |= self.s.end_window as u8;
            } else {
                self.s.error = true;
            }
        }
    }
}
