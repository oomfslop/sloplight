/**
 * @file src/rust_video.h
 * @brief C ABI of the video code in crates/server.
 */
#pragma once

#include "rust.h"

#include <cstddef>
#include <cstdint>

struct AVBufferRef;
struct AVCodecContext;
struct AVDictionary;
struct AVFrame;
struct AVHWFramesContext;

// The capture and encode backends still in C++, as the Rust code calls them
extern "C" {
  struct rust_video_display_t;
  struct rust_video_image_t;
  struct rust_video_converter_t;  ///< an encode device
  struct rust_video_pyrowave_t;

  struct rust_video_config_t {
    int width;
    int height;
    int framerate;
    int framerate_x100;
    int bitrate_kbps;
    int slices_per_frame;
    int reference_frames;
    int video_format;
    bool ten_bit;
    bool yuv444;
    bool force_sdr;
    bool prefer_ten_bit_sdr;
    bool rtx_hdr;
    bool intra_refresh;
    bool vrr_low_latency;
    bool efficient;
    bool needs_stable_images;
    rust_str_t desk_client;
  };

  struct rust_video_adapter_t {
    std::int32_t high;
    std::uint32_t low;
  };

  struct rust_video_geometry_t {
    int offset_x;
    int offset_y;
    int env_width;
    int env_height;
    int env_logical_width;
    int env_logical_height;
    int width;
    int height;
    int logical_width;
    int logical_height;
  };

  struct rust_video_input_geometry_t {
    std::uint64_t generation;
    std::uint64_t sequence;
    bool valid;
    int offset_x;
    int offset_y;
    int desktop_width;
    int desktop_height;
  };

  struct rust_video_color_t {
    int colorspace;  ///< video::colorspace_e
    bool full_range;
    unsigned bit_depth;
  };

  // How long ago, -1 for unknown
  struct rust_video_timestamps_t {
    std::int64_t captured_ns;
    std::int64_t processed_ns;
  };

  struct rust_video_encode_params_t {
    rust_video_config_t config;
    int pix_fmt;  ///< platf::pix_fmt_e
    rust_video_color_t color;
    const void *hdr_metadata;  ///< SS_HDR_METADATA, null for none
  };

  struct rust_video_pyrowave_params_t {
    int width;
    int height;
    bool yuv444;
    rust_video_color_t color;
    bool rtx_hdr;
    int framerate;
    int bitrate_kbps;
    bool length_prefixed;
    int packet_size;
    int critical_fec_percentage;
    std::size_t min_parity_shards;
  };

  struct rust_video_sink_t {
    void *context;
    bool (*has_cursor)(void *context);
    rust_video_image_t *(*pull)(void *context);  ///< null once the capture has to end
    // The image as rust_video_image_info_t::address. False once the capture has to end.
    bool (*push)(void *context, const void *address, const rust_video_timestamps_t *timestamps, bool placeholder);
    bool (*report_idle)(void *context);
  };

  struct rust_video_image_info_t {
    const void *address;
    bool shared_with_devices;
  };

  // What is returned by pointer is freed by its free_ function; null is a failure
  struct rust_video_backends_t {
    void (*get_display_names)(int mem_type, void *context, rust_write_bytes_t write);
    rust_video_display_t *(*open_display)(int mem_type, rust_str_t name, const rust_video_config_t *config, const rust_video_adapter_t *adapter, bool pad_output);
    // A display without a screen, for encoder probes or black frames; null where there is none
    rust_video_display_t *(*open_synthetic_display)(int mem_type, const rust_video_config_t *config, const rust_video_adapter_t *adapter, bool black);
    void (*free_display)(rust_video_display_t *display);
    void (*get_geometry)(const rust_video_display_t *display, rust_video_geometry_t *geometry);
    bool (*get_input_geometry)(const rust_video_display_t *display, rust_video_input_geometry_t *geometry);
    void (*get_input_output)(const rust_video_display_t *display, void *context, rust_write_bytes_t write);
    bool (*get_refresh_rate)(const rust_video_display_t *display, int *numerator, int *denominator);
    bool (*get_adapter)(const rust_video_display_t *display, rust_video_adapter_t *adapter);
    bool (*is_hdr)(rust_video_display_t *display);
    bool (*get_hdr_metadata)(rust_video_display_t *display, void *metadata);
    int (*capture)(rust_video_display_t *display, const rust_video_sink_t *sink);  ///< platf::capture_e
    bool (*is_event_driven)(const rust_video_display_t *display);
    void (*request_refresh)(rust_video_display_t *display);
    void (*request_stop)(rust_video_display_t *display);
    void (*prepare_for_reinit)(rust_video_display_t *display);
    bool (*commit_pending_metadata)(rust_video_display_t *display);
    bool (*is_codec_supported)(rust_video_display_t *display, rust_str_t codec, const rust_video_config_t *config);

    rust_video_image_t *(*create_image)(rust_video_display_t *display, rust_video_image_info_t *info);
    void (*free_image)(rust_video_image_t *image);
    bool (*fill_placeholder)(rust_video_display_t *display, rust_video_image_t *image);
    const std::uint8_t *(*get_pixels)(const rust_video_image_t *image, std::size_t *length, std::size_t *row_pitch);
    // Whether C++ holds it besides its handle
    bool (*is_retained)(const rust_video_image_t *image);

    // in_memory is set and null returned if the CPU converts the images
    rust_video_converter_t *(*create_avcodec)(rust_video_display_t *display, const rust_video_encode_params_t *params, bool *in_memory);
    rust_video_converter_t *(*create_nvenc)(rust_video_display_t *display, const rust_video_encode_params_t *params);
    rust_video_converter_t *(*create_amf)(rust_video_display_t *display, const rust_video_encode_params_t *params);
    void (*free_converter)(rust_video_converter_t *converter);
    // 0, or for AMF its lifecycle::initialization_failure_e
    int (*initialize)(rust_video_converter_t *converter);
    bool (*convert)(rust_video_converter_t *converter, rust_video_image_t *image, rust_video_timestamps_t *timestamps, bool *repeat);
    void *(*get_encoder)(rust_video_converter_t *converter);  ///< rust_nvenc_encoder_t or rust_amf_encoder_t
    bool (*close)(rust_video_converter_t *converter);
    bool (*is_converter_codec_supported)(rust_video_converter_t *converter, rust_str_t codec, const rust_video_config_t *config);
    AVBufferRef *(*create_device_context)(rust_video_converter_t *converter, int derived_type);
    void (*init_frames_context)(rust_video_converter_t *converter, AVHWFramesContext *frames);
    void (*init_codec_options)(rust_video_converter_t *converter, AVCodecContext *context, AVDictionary **options);
    bool (*set_frame)(rust_video_converter_t *converter, AVFrame *frame, AVBufferRef *frames);
    AVFrame *(*get_frame)(rust_video_converter_t *converter);

    rust_video_pyrowave_t *(*create_pyrowave)(rust_video_display_t *display, const rust_video_pyrowave_params_t *params);
    void (*free_pyrowave)(rust_video_pyrowave_t *encoder);
    // As pyrowave::host::encoder_t::encode
    int (*encode_pyrowave)(rust_video_pyrowave_t *encoder, rust_video_image_t *image, void *context, rust_write_bytes_t write, std::size_t *critical_bytes);
    void (*set_pyrowave_bitrate)(rust_video_pyrowave_t *encoder, int bitrate_kbps);
    void (*start_pyrowave_frame)(rust_video_pyrowave_t *encoder, std::int64_t ago_ns);

    // Writes why not
    bool (*probe_pyrowave)(const rust_video_adapter_t *adapter, void *context, rust_write_bytes_t write);

    void (*map_output_name)(rust_str_t name, void *context, rust_write_bytes_t write);
    bool (*is_output_active)(rust_str_t name);
    void (*set_thread_priority)(bool critical);  ///< else high
    void (*enable_mouse_keys)();
#ifdef __linux__
    // In nits, 0 for none. The generation changes with it.
    int (*get_rtx_hdr_peak)(std::uint32_t *generation);
    bool has_cuda;
    bool has_vulkan;
#endif
#ifdef _WIN32
    bool (*has_active_physical_display)();
    // The GPU the last WGC capture ran on and its output
    bool (*get_wgc_adapter)(rust_video_adapter_t *adapter, void *context, rust_write_bytes_t write_output);
    bool (*resolve_output_adapter)(rust_str_t output, rust_video_adapter_t *adapter);
    // The output a stream would capture
    bool (*resolve_automatic_output)(const rust_video_adapter_t *required, rust_video_adapter_t *adapter, void *context, rust_write_bytes_t write_output);
    // The configured GPU. prefer_any takes the one with the most memory if none is configured.
    void (*resolve_adapter)(bool prefer_any, void *context, void (*write)(void *context, const rust_video_adapter_t *adapter, rust_str_t status, rust_str_t description, rust_str_t pnp_id));
#endif
  };

  // Once, before the first encoder probe
  void rust_video_set_backends(const rust_video_backends_t *backends);

  struct rust_video_request_t {
    rust_video_config_t stream;
    int source;  ///< video::capture_source_e
    bool has_output;
    rust_str_t output;
    int csc_mode;
    int encoding_framerate;
    int client_bitrate_kbps;
    int rtx_hdr_peak_nits;
    bool hide_cursor;
    bool quiet_idle;
    int packet_size;
    bool length_prefixed;
    std::size_t min_parity_shards;
  };

  struct rust_video_packet_handle_t;

  // The ages are how long ago, -1 for unknown
  struct rust_video_packet_t {
    rust_video_packet_handle_t *handle;  ///< freed by rust_video_free_packet
    const std::uint8_t *data;
    std::size_t length;
    std::int64_t frame;
    bool idr;
    bool after_invalidation;
    std::int64_t captured_ns;
    std::int64_t processed_ns;
    std::size_t critical_bytes;
    int detail_fec_percentage;
    std::size_t wire_budget;
  };

  // input::touch_port_t
  struct rust_video_touch_port_t {
    int offset_x;
    int offset_y;
    int width;
    int height;
    int env_width;
    int env_height;
    float client_offset_x;
    float client_offset_y;
    float inverse_scale;
    float logical_scale;
    int env_logical_width;
    int env_logical_height;
    std::uint64_t generation;
    std::uint64_t sequence;
    bool valid;
    rust_str_t output;
  };

  // The streaming session. What's taken is the last one raised, false if there is none.
  struct rust_video_client_t {
    bool (*is_shut_down)(void *context);
    void (*shut_down)(void *context);
    bool (*is_target_valid)(void *context);
    bool (*take_idr_request)(void *context);
    bool (*take_invalidation)(void *context, std::int64_t *first, std::int64_t *last);
    bool (*take_bitrate)(void *context, int *kbps);
    bool (*take_size)(void *context, int *width, int *height);
    void (*set_hdr_mode)(void *context, const void *metadata);  ///< SS_HDR_METADATA, null for SDR
    void (*publish_touch_port)(void *context, const rust_video_touch_port_t *port);
    // replaces_pending drops the session's packet that wasn't sent yet
    void (*send)(void *context, const rust_video_packet_t *packet, bool replaces_pending);
    void (*free)(void *context);
  };

  // Streams until the session is shut down
  void rust_video_run(void *context, const rust_video_client_t *client, const rust_video_request_t *request);
  void rust_video_get_replacements(const rust_video_packet_handle_t *packet, void *context, void (*write)(void *context, const rust_video_replacement_t *replacement));
  void rust_video_free_packet(rust_video_packet_handle_t *packet);

  // Of HEVC and AV1 1 is unsupported, 2 is 8 bits and 3 is HDR too; of PyroWave 2 is supported.
  // 0 is unknown.
  struct rust_video_modes_t {
    int hevc;
    int av1;
    int pyrowave;
    bool yuv444[3][2];  ///< H.264, HEVC, AV1, with 8 and with 10 bits
    bool invalidates_references;
  };

  // Of the last successful probe
  rust_video_modes_t rust_video_get_modes();
  // True if an encoder works, probed or from the cache. Not while a stream runs.
  bool rust_video_probe_encoders();
  // These two are for the current settings and GPU
  bool rust_video_has_attempted_probe();
  bool rust_video_has_successful_probe();
  bool rust_video_has_failed_probe();
  // What the current GPU can do, with its identity. False if that isn't known; probe finds out.
  bool rust_video_get_advertised_modes(bool probe, rust_video_modes_t *modes, void *context, rust_write_bytes_t write_adapter);
#ifdef _WIN32
  // Expects the encoders on the GPU of a virtual display Windows doesn't list yet. Returns a lease.
  std::uint64_t rust_video_set_adapter_hint(rust_video_adapter_t adapter);
  void rust_video_clear_adapter_hint(std::uint64_t lease);
#endif

  // Below 0 opens the current one again
  void rust_video_switch_display(int index);
  void rust_video_toggle_cursor();
  void rust_video_add_cursor_hide_request(int delta);
}

namespace video {
  void register_backends();
}
