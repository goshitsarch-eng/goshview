/* Lets the Rust tests call linux/src/encoder/tr_sw_csc.c without knowing the
 * layout of tr_frame_t. */

#include <string.h>

#include "tr_capture.h"
#include "tr_sw_abi.h"

int csc_to_i420(const uint8_t *data, size_t size, uint32_t width, uint32_t height,
                uint32_t stride, uint32_t fourcc, int y_invert,
                uint32_t dst_width, uint32_t dst_height,
                uint8_t *y, uint32_t y_stride,
                uint8_t *u, uint8_t *v, uint32_t uv_stride) {
    tr_frame_t frame;
    memset(&frame, 0, sizeof(frame));
    frame.shm_data = data;
    frame.shm_size = size;
    frame.width = width;
    frame.height = height;
    frame.stride = stride;
    frame.drm_format = fourcc;
    frame.y_invert = y_invert != 0;
    return tr_sw_frame_to_i420(&frame, dst_width, dst_height, y, y_stride, u, v, uv_stride);
}
