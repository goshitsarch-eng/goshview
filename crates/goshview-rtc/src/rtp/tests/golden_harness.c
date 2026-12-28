/* Golden-output generator for the Rust port of rtp_rtcp.c, media_clock.h and
 * the playout delay policy. The scenario generators here are mirrored in
 * golden.rs: keep the two in step. From the repository root:
 *
 *   cmake -S tailrtc -B /tmp/tailrtc -DTAILRTC_CRYPTO_BACKEND=openssl
 *   cmake --build /tmp/tailrtc --target tailrtc
 *   gcc -O2 -std=c11 -D_DEFAULT_SOURCE -Itailrtc/include -Itailrtc/src -Ishared \
 *       crates/goshview-rtc/src/rtp/tests/golden_harness.c /tmp/tailrtc/libtailrtc.a \
 *       -lssl -lcrypto -lpthread -lm -o /tmp/golden
 *   /tmp/golden > crates/goshview-rtc/src/rtp/tests/golden_digests.rs
 *
 * `golden vectors` prints the readable packets inlined in golden.rs, and
 * `golden packetizer|rtcp|clock SEED` dumps one scenario for debugging. */
#include "media_clock.h"
#include "tailrtc_internal.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* ---- shared PRNG and serialization ---- */
static uint64_t rng_s;
static void rng_seed(uint64_t s) { rng_s = s * 0x9E3779B97F4A7C15ULL | 1ULL; }
static uint64_t rnd(void)
{
    rng_s ^= rng_s >> 12;
    rng_s ^= rng_s << 25;
    rng_s ^= rng_s >> 27;
    return rng_s * 2685821657736338717ULL;
}
static uint32_t below(uint32_t n) { return (uint32_t)((rnd() >> 32) % n); }

static uint8_t out[1u << 22];
static size_t out_len;
static void put(const void *p, size_t n)
{
    if (out_len + n > sizeof(out)) { fprintf(stderr, "overflow\n"); exit(1); }
    memcpy(out + out_len, p, n);
    out_len += n;
}
static void put64(uint64_t v)
{
    uint8_t b[8];
    for (int i = 0; i < 8; i++) b[i] = (uint8_t)(v >> (56 - 8 * i));
    put(b, 8);
}
static uint64_t fnv(const uint8_t *p, size_t n)
{
    uint64_t h = 0xcbf29ce484222325ULL;
    for (size_t i = 0; i < n; i++) { h ^= p[i]; h *= 0x100000001b3ULL; }
    return h;
}

/* ---- packetizer ---- */
typedef struct {
    uint8_t slot[65536];
    uint8_t first[65536];
    size_t first_len;
    int count;
} sink_t;

static uint8_t *acq(void *ctx, size_t *cap)
{
    sink_t *s = ctx;
    *cap = sizeof(s->slot);
    return s->slot;
}
static int commit(void *ctx, size_t len)
{
    sink_t *s = ctx;
    if (s->count == 0) {
        memcpy(s->first, s->slot, len);
        s->first_len = len;
    }
    s->count++;
    put64(len);
    put(s->slot, len);
    return 0;
}

static uint8_t rnd_byte(void)
{
    uint32_t r = below(8);
    if (r == 0) return 0;
    if (r == 1) return 1;
    return (uint8_t)below(256);
}

/* Sizes on and around the packetizer's decision points. */
static int boundary;
static int boundary_h265;
static uint32_t boundary_max;

static uint32_t boundary_len(void)
{
    uint32_t k = 1 + below(3);
    uint32_t r;
    if (below(2)) r = boundary_max;
    else r = boundary_h265 ? k * (boundary_max - 3) + 2 : k * (boundary_max - 2) + 1;
    return r + below(3) - 1;
}

static void gen_boundary_sets(uint8_t *v, size_t *vl, uint8_t *s, size_t *sl, uint8_t *p, size_t *pl)
{
    uint32_t total = boundary_max + below(3) - 1;
    if (boundary_h265) {
        uint32_t sum = total - 8;
        *vl = 2 + below(sum / 3);
        *sl = 2 + below(sum / 3);
        *pl = sum - *vl - *sl;
    } else {
        uint32_t sum = total - 5;
        *vl = 2;
        *sl = 2 + below(sum - 3);
        *pl = sum - *sl;
    }
    for (size_t i = 0; i < *vl; i++) v[i] = (uint8_t)below(256);
    for (size_t i = 0; i < *sl; i++) s[i] = (uint8_t)below(256);
    for (size_t i = 0; i < *pl; i++) p[i] = (uint8_t)below(256);
}

static size_t gen_frame(uint8_t *f, int avcc)
{
    size_t n = 0;
    uint32_t nals = below(12) == 0 ? 0 : 1 + below(5);
    if (!avcc && below(8) == 0) {
        uint32_t junk = 1 + below(5);
        for (uint32_t i = 0; i < junk; i++) f[n++] = rnd_byte();
    }
    for (uint32_t k = 0; k < nals; k++) {
        uint32_t len = below(3) == 0 ? 200 + below(3000) : 1 + below(40);
        if (boundary && below(2)) len = boundary_len();
        if (avcc) {
            uint32_t coded = len;
            if (below(20) == 0) coded = below(2) ? 0 : len + 1 + below(5000);
            tailrtc_wr_be32(f + n, coded);
            n += 4;
        } else {
            if (below(2)) f[n++] = 0;
            f[n++] = 0; f[n++] = 0; f[n++] = 1;
        }
        for (uint32_t i = 0; i < len; i++) f[n++] = rnd_byte();
    }
    if (nals == 0) {
        uint32_t junk = 1 + below(6);
        for (uint32_t i = 0; i < junk; i++) f[n++] = (uint8_t)(2 + below(250));
    }
    if (avcc && below(10) == 0) {
        uint32_t junk = 1 + below(3);
        for (uint32_t i = 0; i < junk; i++) f[n++] = rnd_byte();
    }
    return n;
}

static size_t gen_set(uint8_t *p)
{
    uint32_t r = below(10);
    size_t len = r == 0 ? 0 : r == 1 ? 1 : r == 2 ? 300 + below(700) : 2 + below(30);
    for (size_t i = 0; i < len; i++) p[i] = (uint8_t)below(256);
    return len;
}

static void run_packetizer(uint64_t seed)
{
    static sink_t sink;
    static uint8_t frame[65536], vps[4096], sps[4096], pps[4096];
    rng_seed(seed);
    memset(&sink, 0, sizeof(sink));

    int h265 = (int)below(2);
    int avcc = (int)below(2);
    static const uint16_t pays[] = {0, 256, 257, 300, 500, 1180, 1200};
    uint32_t pi = below(8);
    uint16_t max_pay = pi == 7 ? (uint16_t)(257 + below(1000)) : pays[pi];
    uint8_t pt = (uint8_t)below(128);
    uint32_t ssrc = (uint32_t)rnd();
    tailrtc_rtp_sender_t s;
    tailrtc_rtp_sender_init(&s, ssrc, pt, max_pay);
    s.seq = (uint16_t)(below(4) == 0 ? 65530 + below(6) : below(65536));
    uint8_t pd = (uint8_t)below(17);
    uint8_t cc = (uint8_t)below(17);
    tailrtc_rtp_sender_set_playout_delay(&s, pd);
    tailrtc_rtp_sender_set_twcc(&s, cc);
    if (below(2)) {
        unsigned min = below(8192);
        unsigned max = below(8192);
        tailrtc_rtp_sender_set_playout_delay_bounds(&s, min, max);
    }
    if (below(2)) {
        tailrtc_rtp_sender_update_playout_delay(&s, (double)below(300) / 10.0 - 1.0);
    }

    boundary = below(4) == 0;
    boundary_h265 = h265;
    boundary_max = (uint32_t)tailrtc_rtp_effective_max_payload(&s);
    size_t flen = gen_frame(frame, avcc);
    int key = (int)below(2);
    size_t vl = gen_set(vps), sl = gen_set(sps), pl = gen_set(pps);
    if (boundary && below(2)) {
        gen_boundary_sets(vps, &vl, sps, &sl, pps, &pl);
        key = 1;
    }
    uint32_t ts = (uint32_t)rnd();

    tailrtc_video_frame_t vf;
    memset(&vf, 0, sizeof(vf));
    vf.codec = h265 ? TAILRTC_CODEC_H265 : TAILRTC_CODEC_H264;
    vf.data = frame;
    vf.len = flen;
    vf.is_avcc = avcc;
    vf.is_keyframe = key;
    vf.vps = vps; vf.vps_len = vl;
    vf.sps = sps; vf.sps_len = sl;
    vf.pps = pps; vf.pps_len = pl;

    put64(tailrtc_video_frame_packet_count(&s, &vf));
    put64(tailrtc_rtp_sender_header_len(&s));
    put64(tailrtc_rtp_sender_twcc_offset(&s));
    put64(tailrtc_rtp_effective_max_payload(&s));
    int rc = h265
        ? tailrtc_h265_packetize_frame(&s, frame, flen, avcc, ts, key, vps, vl, sps, sl,
                                       pps, pl, acq, commit, &sink)
        : tailrtc_h264_packetize_frame(&s, frame, flen, avcc, ts, key, sps, sl, pps, pl,
                                       acq, commit, &sink);
    put64((uint64_t)(int64_t)rc);
    put64(s.packets_sent);
    put64(s.octets_sent);
    put64(s.seq);
    put64(s.last_rtp_ts);

    if (sink.count > 0) {
        static uint8_t rtx[70000];
        size_t hdr = tailrtc_rtp_sender_header_len(&s);
        uint8_t rtx_pt = (uint8_t)below(256);
        uint32_t rtx_ssrc = (uint32_t)rnd();
        uint16_t rtx_seq = (uint16_t)below(65536);
        uint8_t off = below(3) == 0 ? (uint8_t)below(32) : tailrtc_rtp_sender_twcc_offset(&s);
        uint16_t tseq = (uint16_t)below(65536);
        int n = tailrtc_rtp_build_rtx_packet(sink.first, hdr, sink.first_len - hdr, rtx_pt,
                                             rtx_ssrc, rtx_seq, off, tseq, rtx, sizeof(rtx));
        put64((uint64_t)(int64_t)n);
        if (n > 0) put(rtx, (size_t)n);
    }

    /* sender report */
    s.last_rtp_mono_ms = below(3) == 0 ? 0 : 1000 + below(100000);
    s.clock_mono_ms = below(2) ? 0 : 1000 + below(100000);
    s.clock_rtp_ts = (uint32_t)rnd();
    uint64_t unix_us = rnd() % 4000000000000000ULL;
    uint64_t now_ms = 1000 + below(100000);
    uint32_t rate = below(2) ? 90000u : 48000u;
    uint8_t sr[28];
    int n = tailrtc_rtcp_build_sr_clock(&s, rate, unix_us, now_ms, sr, sizeof(sr));
    put64((uint64_t)(int64_t)n);
    put(sr, sizeof(sr));
}

/* ---- RTCP parser ---- */
#define LOCAL_SSRC 0xCAFEBABEu

static size_t gen_rtcp(uint8_t *p, uint64_t now_us)
{
    size_t n = 0;
    uint32_t count = 1 + below(4);
    for (uint32_t k = 0; k < count; k++) {
        static const uint8_t pts[] = {200, 201, 202, 204, 205, 205, 206, 206};
        uint8_t pt = pts[below(8)];
        static const uint8_t fmts[] = {0, 1, 1, 1, 2, 3, 4, 4, 15, 15, 31};
        uint8_t fmt = fmts[below(11)];
        uint32_t words = below(5) == 0 ? below(90) : below(14);
        size_t bytes = ((size_t)words + 1) * 4;
        uint8_t version = below(30) == 0 ? (uint8_t)below(4) : 2;
        p[n] = (uint8_t)((version << 6) | fmt);
        p[n + 1] = pt;
        tailrtc_wr_be16(p + n + 2, (uint16_t)words);
        for (size_t i = 4; i < bytes; i += 4) {
            uint32_t v = below(2) ? LOCAL_SSRC : (uint32_t)rnd();
            if (below(6) == 0) v = below(4);
            tailrtc_wr_be32(p + n + i, v);
        }
        /* plausible LSR / DLSR in the first report block */
        if (pt == 201 && bytes >= 32 && below(2)) {
            uint64_t sec = now_us / 1000000ULL + 2208988800ULL;
            uint64_t usec = now_us % 1000000ULL;
            uint32_t mid = (uint32_t)(((sec & 0xFFFFu) << 16) | (((usec << 16) / 1000000ULL) & 0xFFFFu));
            uint32_t dlsr = below(3) == 0 ? 0 : below(200000);
            uint32_t rtt = below(5) == 0 ? 0 : below(100000);
            if (below(8) == 0) rtt = 0u - rtt;
            if (below(8) == 0) rtt = below(4);
            tailrtc_wr_be32(p + n + 8, LOCAL_SSRC);
            tailrtc_wr_be32(p + n + 24, mid - dlsr - rtt);
            tailrtc_wr_be32(p + n + 28, dlsr);
        }
        n += bytes;
    }
    if (below(5) == 0) n -= below((uint32_t)(n < 12 ? n : 12));
    if (below(8) == 0 && n > 0) {
        uint32_t at = below((uint32_t)n);
        p[at] = (uint8_t)below(256);
    }
    return n;
}

static void run_rtcp(uint64_t seed)
{
    static uint8_t pkt[4096];
    rng_seed(seed);
    tailrtc_rtcp_fir_state_t fir = {0, 0};
    for (int round = 0; round < 8; round++) {
        uint64_t now_us = rnd() % 4000000000000000ULL;
        size_t n = gen_rtcp(pkt, now_us);
        static tailrtc_rtcp_events_t ev;
        tailrtc_rtcp_parse_compound(pkt, n, LOCAL_SSRC, now_us, &fir, &ev);
        put64((uint64_t)((ev.got_rr) | (ev.got_pli << 1) | (ev.got_fir << 2) | (ev.got_nack << 3) |
                         (ev.got_twcc << 4)));
        uint64_t rtt_bits = 0;
        if (ev.rtt_ms > 0.0) memcpy(&rtt_bits, &ev.rtt_ms, 8);
        put64(rtt_bits);
        put64(ev.nack_seq_count);
        for (size_t i = 0; i < ev.nack_seq_count; i++) put64(ev.nack_seqs[i]);
        put64(ev.got_twcc ? (uint64_t)(ev.twcc_pkt - pkt) : 0);
        put64(ev.got_twcc ? ev.twcc_len : 0);
    }
}

/* ---- media clock ---- */
static void run_clock(uint64_t seed)
{
    rng_seed(seed);
    tr_media_audio_clock_t a = {0, 0};
    int anchored = 0, has_sent = 0;
    int64_t last_pts = 0;
    tr_media_audio_rtp_clock_t r = {0, 0, 0, 0};
    uint64_t vlast = 0;
    int64_t pts_base = (int64_t)below(1000000);
    uint32_t ts_base = (uint32_t)rnd();
    uint64_t vpts = below(1000);
    for (int i = 0; i < 200; i++) {
        pts_base += (int64_t)below(30000);
        if (below(10) == 0) pts_base += (int64_t)below(400000) - 200000;
        int has = below(8) != 0;
        int disc = below(30) == 0;
        uint32_t frames = 1 + below(960);
        int reset = tr_media_audio_clock_sync(&a, pts_base, has, last_pts, has_sent, 48000, 960,
                                              &anchored, disc);
        int64_t pts = tr_media_audio_take(&a, frames, 48000);
        put64((uint64_t)reset);
        put64((uint64_t)pts);
        if (below(3) == 0) { last_pts = pts; has_sent = 1; }

        ts_base += below(1500);
        if (below(10) == 0) ts_base += below(20000) - 10000u;
        int rhas = below(8) != 0;
        int rdisc = below(30) == 0;
        uint32_t accum = below(960);
        int rreset = tr_media_audio_rtp_sync(&r, ts_base, rhas, accum, 960, rdisc);
        put64((uint64_t)rreset);
        if (below(2) == 0) put64(tr_media_audio_rtp_commit(&r, 960));
        put64(r.rtp_ts);

        if (below(4) != 0) vpts += below(40000);
        put64(tr_media_video_pts_us(&vlast, below(20) == 0 ? vpts / 2 : vpts));
    }
}

/* ---- playout delay policy (tailrtc_media.c) ---- */
static void run_playout(tailrtc_t *rtc, uint64_t seed)
{
    rng_seed(seed);
    static const uint64_t ages[] = {0, 500000, 1500000, 2500000, 5000000, 9000000, 12000000, 30000000};
    static const double rtts[] = {0.0, 1.5, 2.9, 3.0, 14.0, 15.0, 17.0, 19.9, 20.0, 45.0, 140.0, 400.0};
    static const double qds[] = {-3.0, 0.0, 4.5, 19.0, 20.0, 34.0, 35.0, 80.0};
    memset(&rtc->rtp_sender, 0, sizeof(rtc->rtp_sender));
    tailrtc_rtp_sender_init(&rtc->rtp_sender, 1u, 96u, 1180u);
    rtc->playout_elevated = 0;
    rtc->last_audio_send_us = 0;
    rtc->last_impairment_us = 0;
    for (int step = 0; step < 24; step++) {
        uint64_t now = tailrtc_now_us();
        rtc->bwe.qdelay_ms = qds[below(8)];
        rtc->bwe.bw_state = below(10) == 0 ? TAILRTC_BW_OVERUSE : 0;
        rtc->bwe.rate_state = 0;
        rtc->bwe.last_loss_rate = below(10) == 0 ? 0.05 : 0.001;
        rtc->bwe.had_overuse = below(6) == 0;
        uint32_t dec = below(9);
        rtc->bwe.last_decrease_us = dec == 8 ? 0 : (int64_t)(now - ages[dec] - 1000);
        int audio = below(2) == 0;
        atomic_store(&rtc->audio_enabled, audio);
        uint32_t aa = below(12);
        if (aa < 8) rtc->last_audio_send_us = now - ages[aa];
        uint32_t ia = below(16);
        if (ia < 8) rtc->last_impairment_us = now - ages[ia];
        else if (ia == 8) rtc->last_impairment_us = 0;
        rtc->io_rtt_ms = 0.0;
        double rtt = rtts[below(12)];
        tailrtc_update_playout_delay(rtc, rtt);
        put64(atomic_load(&rtc->rtp_sender.playout_delay_packed));
        put64((uint64_t)rtc->playout_elevated);
        put64(rtc->last_audio_send_us != 0);
        /* carry the state over as ages relative to the next step's clock */
        if (rtc->last_impairment_us) rtc->last_impairment_us = now - 4000000ULL;
        if (rtc->last_audio_send_us) rtc->last_audio_send_us = now - 1000000ULL;
    }
}

static tailrtc_t *g_rtc;
static void run_playout_seed(uint64_t seed) { run_playout(g_rtc, seed); }

/* Digest of a whole family of scenarios, split into blocks so a failure is
 * narrowed down to a range of seeds. */
static void blocks(const char *name, void (*fn)(uint64_t), int nblocks, int per_block)
{
    printf("pub(super) const %s: [u64; %d] = [\n", name, nblocks);
    for (int b = 0; b < nblocks; b++) {
        uint64_t h = 0xcbf29ce484222325ULL;
        for (int i = 0; i < per_block; i++) {
            out_len = 0;
            fn((uint64_t)(b * per_block + i) + 1);
            h ^= fnv(out, out_len);
            h *= 0x100000001b3ULL;
        }
        printf("    0x%016llx,\n", (unsigned long long)h);
    }
    printf("];\n");
}

static void hexline(const char *name, const uint8_t *p, size_t n)
{
    printf("%s: ", name);
    for (size_t i = 0; i < n; i++) printf("%02x", p[i]);
    printf("\n");
}

static int hex_commit(void *ctx, size_t len)
{
    sink_t *s = ctx;
    s->count++;
    hexline("packet", s->slot, len);
    return 0;
}

/* Readable fixed vectors, inlined in the Rust tests. */
static void vectors(void)
{
    static sink_t sink;
    uint8_t sps[] = {0x67, 0x42, 0xc0, 0x1f};
    uint8_t pps[] = {0x28, 0xce, 0x3c, 0x80};
    uint8_t frame[4 + 3 + 600];
    size_t n = 0;
    frame[n++] = 0; frame[n++] = 0; frame[n++] = 0; frame[n++] = 1;
    frame[n++] = 0x06; frame[n++] = 0x05;
    frame[n++] = 0; frame[n++] = 0; frame[n++] = 1;
    frame[n++] = 0x65;
    for (int i = 0; i < 500; i++) frame[n++] = (uint8_t)(2 + i % 200);

    tailrtc_rtp_sender_t s;
    tailrtc_rtp_sender_init(&s, 0x11223344u, 104, 257);
    tailrtc_rtp_sender_set_playout_delay(&s, 5);
    tailrtc_rtp_sender_set_twcc(&s, 3);
    tailrtc_rtp_sender_set_playout_delay_bounds(&s, 0x123, 0xabc);
    printf("-- h264\n");
    tailrtc_h264_packetize_frame(&s, frame, n, 0, 0x01020304u, 1, sps, sizeof(sps), pps,
                                 sizeof(pps), acq, hex_commit, &sink);

    uint8_t vps[] = {0x40, 0x01, 0x0c};
    uint8_t hsps[] = {0x42, 0x01, 0x01};
    uint8_t hpps[] = {0x44, 0x01, 0xc1};
    uint8_t hframe[4 + 400];
    tailrtc_wr_be32(hframe, 400);
    hframe[4] = 19 << 1; hframe[5] = 1;
    for (int i = 2; i < 400; i++) hframe[4 + i] = (uint8_t)(i % 251);
    tailrtc_rtp_sender_init(&s, 0xcafebabeu, 108, 300);
    printf("-- h265\n");
    tailrtc_h265_packetize_frame(&s, hframe, sizeof(hframe), 1, 0x0a0b0c0du, 1, vps, sizeof(vps),
                                 hsps, sizeof(hsps), hpps, sizeof(hpps), acq, hex_commit, &sink);
    uint8_t sr[28];
    s.last_rtp_mono_ms = 10000;
    tailrtc_rtcp_build_sr(&s, 1700000000123456ULL, 10500, sr, sizeof(sr));
    printf("-- sr\n");
    hexline("sr", sr, 28);
}

int main(int argc, char **argv)
{
    if (argc > 1 && strcmp(argv[1], "vectors") == 0) {
        vectors();
        return 0;
    }
    if (argc > 2) {
        /* dump one scenario for debugging */
        out_len = 0;
        uint64_t seed = strtoull(argv[2], NULL, 10);
        if (strcmp(argv[1], "packetizer") == 0) run_packetizer(seed);
        if (strcmp(argv[1], "rtcp") == 0) run_rtcp(seed);
        if (strcmp(argv[1], "clock") == 0) run_clock(seed);
        hexline("out", out, out_len);
        return 0;
    }
    g_rtc = calloc(1, sizeof(*g_rtc));
    printf("//! Generated by `golden_harness.c`, see there for how to run it. Each entry\n");
    printf("//! digests a block of consecutive seeds of one scenario family.\n\n");
    printf("pub(super) const PACKETIZER_PER_BLOCK: u64 = 250;\n");
    printf("pub(super) const RTCP_PER_BLOCK: u64 = 500;\n");
    printf("pub(super) const CLOCK_PER_BLOCK: u64 = 50;\n");
    printf("pub(super) const PLAYOUT_PER_BLOCK: u64 = 100;\n\n");
    blocks("PACKETIZER", run_packetizer, 20, 250);
    blocks("RTCP", run_rtcp, 20, 500);
    blocks("CLOCK", run_clock, 10, 50);
    blocks("PLAYOUT", run_playout_seed, 10, 100);
    return 0;
}
