/*
 * A minimal host on the original C TailRTC library, used to check that the Rust
 * viewer interoperates with it. See run.sh.
 *
 * usage: c_host OFFER_FILE ANSWER_FILE H264|H265
 *
 * It sends synthetic video and audio, echoes data channel messages and exits
 * when told to "stop" or after 30 seconds. tests/interop_c.rs builds the same
 * frames independently and compares them byte for byte.
 */
#define _DEFAULT_SOURCE
#include "tailrtc.h"

#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#define FRAME_CAP 65536
#define ECHO_SLOTS 64

static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static int connected;
static int disconnected;
static int want_keyframe;
static int stop;
static int labels_open;
static struct {
    uint8_t data[256];
    size_t len;
} echo[ECHO_SLOTS];
static unsigned echo_head, echo_tail;

static void on_connected(void *ud) {
    (void)ud;
    pthread_mutex_lock(&lock);
    connected = 1;
    pthread_mutex_unlock(&lock);
}

static void on_disconnected(void *ud) {
    (void)ud;
    pthread_mutex_lock(&lock);
    disconnected = 1;
    pthread_mutex_unlock(&lock);
}

static void on_request_keyframe(void *ud) {
    (void)ud;
    pthread_mutex_lock(&lock);
    want_keyframe = 1;
    pthread_mutex_unlock(&lock);
}

static void on_open(void *ud, const char *label) {
    (void)ud;
    fprintf(stderr, "c_host: data channel open: %s\n", label);
    pthread_mutex_lock(&lock);
    labels_open++;
    pthread_mutex_unlock(&lock);
}

static void on_message(void *ud, const uint8_t *data, size_t len) {
    (void)ud;
    pthread_mutex_lock(&lock);
    if (len == 4 && memcmp(data, "stop", 4) == 0) {
        stop = 1;
    } else if (len <= sizeof(echo[0].data) && echo_head - echo_tail < ECHO_SLOTS) {
        memcpy(echo[echo_head % ECHO_SLOTS].data, data, len);
        echo[echo_head % ECHO_SLOTS].len = len;
        echo_head++;
    }
    pthread_mutex_unlock(&lock);
}

/* Appends a start code, a NAL header and `len` bytes that cannot contain one. */
static size_t put_nal(uint8_t *out, const uint8_t *header, size_t header_len, size_t len,
                      uint32_t seed) {
    size_t n = 0;
    out[n++] = 0;
    out[n++] = 0;
    out[n++] = 0;
    out[n++] = 1;
    memcpy(out + n, header, header_len);
    n += header_len;
    for (size_t i = 0; i < len; i++) {
        out[n++] = (uint8_t)(0x80u | (uint8_t)((uint32_t)i * 31u + seed));
    }
    return n;
}

static size_t access_unit(uint8_t *out, int h265, uint32_t index, int keyframe) {
    size_t n = 0;
    if (keyframe) {
        if (h265) {
            static const uint8_t vps[] = {0x40, 0x01}, sps[] = {0x42, 0x01},
                                 pps[] = {0x44, 0x01}, idr[] = {0x26, 0x01};
            n += put_nal(out + n, vps, 2, 16, 1);
            n += put_nal(out + n, sps, 2, 20, 2);
            n += put_nal(out + n, pps, 2, 6, 3);
            n += put_nal(out + n, idr, 2, 30000, index);
        } else {
            static const uint8_t sps = 0x67, pps = 0x68, idr = 0x65;
            n += put_nal(out + n, &sps, 1, 20, 1);
            n += put_nal(out + n, &pps, 1, 6, 2);
            n += put_nal(out + n, &idr, 1, 30000, index);
        }
    } else {
        size_t len = 100 + ((size_t)index * 977) % 9000;
        if (h265) {
            static const uint8_t slice[] = {0x02, 0x01};
            n += put_nal(out + n, slice, 2, len, index);
        } else {
            static const uint8_t slice = 0x41;
            n += put_nal(out + n, &slice, 1, len, index);
        }
    }
    return n;
}

static char *read_file(const char *path) {
    FILE *f = fopen(path, "rb");
    if (!f) return NULL;
    char *text = calloc(1, 65536);
    if (text && fread(text, 1, 65535, f) == 0) {
        free(text);
        text = NULL;
    }
    fclose(f);
    return text;
}

int main(int argc, char **argv) {
    if (argc != 4) {
        fprintf(stderr, "usage: %s OFFER_FILE ANSWER_FILE H264|H265\n", argv[0]);
        return 2;
    }
    int h265 = strcmp(argv[3], "H265") == 0;
    char *offer = read_file(argv[1]);
    if (!offer) return 2;

    tailrtc_config_t config;
    memset(&config, 0, sizeof(config));
    config.on_connected = on_connected;
    config.on_disconnected = on_disconnected;
    config.on_request_keyframe = on_request_keyframe;
    config.on_datachannel_open = on_open;
    config.on_datachannel_message = on_message;
    tailrtc_t *rtc = tailrtc_create(&config);
    if (!rtc) return 1;
    tailrtc_set_preferred_codec(rtc, argv[3]);

    static char answer[65536];
    const char *ips[] = {"127.0.0.1"};
    int rc = tailrtc_handle_offer(rtc, offer, ips, 1, answer, sizeof(answer));
    if (rc != 0) {
        fprintf(stderr, "c_host: handle_offer failed: %d\n", rc);
        return 1;
    }
    /* Appear complete or not at all. */
    char tmp[4096];
    snprintf(tmp, sizeof(tmp), "%s.tmp", argv[2]);
    FILE *f = fopen(tmp, "wb");
    if (!f) return 1;
    fputs(answer, f);
    fclose(f);
    if (rename(tmp, argv[2]) != 0) return 1;

    static uint8_t frame[FRAME_CAP];
    uint32_t index = 0;
    for (int tick = 0; tick < 30000 / 4; tick++) {
        pthread_mutex_lock(&lock);
        int ready = connected, gone = disconnected, done = stop;
        int keyframe = want_keyframe;
        want_keyframe = 0;
        unsigned head = echo_head;
        pthread_mutex_unlock(&lock);
        if (gone || done) break;

        while (echo_tail != head) {
            tailrtc_send_datachannel_binary(rtc, echo[echo_tail % ECHO_SLOTS].data,
                                            echo[echo_tail % ECHO_SLOTS].len);
            pthread_mutex_lock(&lock);
            echo_tail++;
            pthread_mutex_unlock(&lock);
        }
        /* Video every 16 ms, audio every 20 ms. */
        if (ready && tick % 4 == 0) {
            keyframe = keyframe || index == 0;
            tailrtc_video_frame_t video;
            memset(&video, 0, sizeof(video));
            video.codec = h265 ? TAILRTC_CODEC_H265 : TAILRTC_CODEC_H264;
            video.data = frame;
            video.len = access_unit(frame, h265, index, keyframe);
            /* The viewer recovers the frame number and kind from this. */
            video.rtp_timestamp_90khz = index * 1500u + (keyframe ? 1u : 0u);
            video.is_keyframe = keyframe;
            tailrtc_send_video_frame_ex(rtc, &video);
            index++;
        }
        if (ready && tick % 5 == 0) {
            uint32_t n = (uint32_t)tick / 5;
            uint8_t opus[4] = {0xfc, (uint8_t)n, (uint8_t)(n >> 8), 0x55};
            tailrtc_send_audio_packet(rtc, opus, sizeof(opus), n * 960u);
        }
        usleep(4000);
    }

    tailrtc_stats_t stats;
    tailrtc_get_stats(rtc, &stats);
    fprintf(stderr,
            "c_host: frames=%llu packets=%llu rtx=%llu nack=%llu pli=%llu rr=%llu rtt_ms=%.2f "
            "target_bps=%u profile=%s labels=%d audio=%llu\n",
            (unsigned long long)stats.frames_sent, (unsigned long long)stats.packets_sent,
            (unsigned long long)stats.retransmitted_packets_sent,
            (unsigned long long)stats.nack_count, (unsigned long long)stats.pli_count,
            (unsigned long long)stats.rtcp_rr_received, stats.rtt_ms, stats.target_bitrate_bps,
            stats.negotiated_profile_level_id, labels_open,
            (unsigned long long)stats.audio_packets_sent);
    int ok = stop && labels_open >= 1;
    tailrtc_destroy(rtc);
    free(offer);
    return ok ? 0 : 1;
}
