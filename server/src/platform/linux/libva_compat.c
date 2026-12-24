/**
 * @file src/platform/linux/libva_compat.c
 * @brief Functions FFmpeg links to that older versions of libva don't have.
 */
#include <va/va.h>

#if !VA_CHECK_VERSION(1, 9, 0)
// vaSyncBuffer stub allows Sunshine built against libva <2.9.0 to link against ffmpeg on libva 2.9.0 or later
VAStatus vaSyncBuffer(VADisplay dpy, VABufferID buf_id, uint64_t timeout_ns) {
  (void) dpy;
  (void) buf_id;
  (void) timeout_ns;
  return VA_STATUS_ERROR_UNIMPLEMENTED;
}
#endif
#if !VA_CHECK_VERSION(1, 21, 0)
// vaMapBuffer2 stub allows Sunshine built against libva <2.21.0 to link against ffmpeg on libva 2.21.0 or later
VAStatus vaMapBuffer2(VADisplay dpy, VABufferID buf_id, void **pbuf, uint32_t flags) {
  (void) flags;
  return vaMapBuffer(dpy, buf_id, pbuf);
}
#endif
