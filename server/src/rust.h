/**
 * @file src/rust.h
 * @brief Declarations for the parts of the server written in Rust (crates/server).
 */
#pragma once

#include <algorithm>
#include <chrono>
#include <cstddef>
#include <cstdint>
#include <functional>
#include <memory>
#include <string>

extern "C" {
  struct rust_port_mapping_t {
    const char *description;
    std::uint16_t port;
    bool tcp;
  };

  void rust_set_logger(void (*write)(int severity, const char *message, std::size_t length));
  void rust_set_log_level(int min_log_level);
  void *rust_publish_service(const char *name, const char *host_name, std::uint16_t port);
  void *rust_map_ports(const rust_port_mapping_t *mappings, std::size_t count, bool open_ipv6);
  void rust_stop_service(void *service);

  using rust_write_bytes_t = void (*)(void *context, const std::uint8_t *data, std::size_t length);
  bool rust_create_credentials(const char *common_name, void *certificate, void *key, rust_write_bytes_t write);

  struct rust_str_t {
    const char *data;
    std::size_t length;
  };

  struct rust_http_header_t {
    rust_str_t name;
    rust_str_t value;
  };

  struct rust_http_request_info_t {
    rust_str_t method;
    rust_str_t path;
    rust_str_t query;
    const rust_http_header_t *query_pairs;
    std::size_t query_pair_count;
    const rust_http_header_t *headers;
    std::size_t header_count;
    rust_str_t body;
    rust_str_t remote_address;
    std::uint16_t remote_port;
    rust_str_t local_address;
    std::uint16_t local_port;
    rust_str_t peer_certificate;
    std::uint64_t connection;
    std::uint64_t grant;  ///< the pairing grant the connection was admitted under, 0 if none
  };

  struct rust_http_request_t;
  using rust_http_done_t = void (*)(void *context, bool ok);
  // Serves the GameStream routes Rust answers: returns null if the server can't start. Without a
  // certificate it serves plain HTTP, with one it admits paired clients only. The other requests
  // go to handle, which owns them until rust_http_free; info is valid during the call only.
  void *rust_http_serve(const char *address, std::uint16_t port, const char *cert_pem, const char *key_pem, bool client_certificates, std::size_t max_body, void *context, void (*handle)(void *context, rust_http_request_t *request, const rust_http_request_info_t *info));
  // The status, headers and close are used by the first call only. sent gets whether the data reached the connection.
  void rust_http_write(rust_http_request_t *request, std::uint16_t status, const rust_http_header_t *headers, std::size_t header_count, bool close, const char *data, std::size_t length, bool last, void *context, rust_http_done_t sent);
  bool rust_http_connected(const rust_http_request_t *request);
  // ended gets true after the timeout, false once the client is gone
  void rust_http_watch(const rust_http_request_t *request, std::uint64_t timeout_ms, void *context, rust_http_done_t ended);
  // Answers 500 if nothing was written
  void rust_http_free(rust_http_request_t *request);

  // Takes the query parameters of a GET as a JSON object, else the body (the nvhttp desk: {call, ...}),
  // and passes JSON. On failure it passes an error message and returns false.
  using rust_webui_query_t = bool (*)(rust_str_t input, void *context, rust_write_bytes_t write);

  // Called on the route threads
  struct rust_nvhttp_platform_t {
    // Runs the task on the worker of the stream mutations, false if another one holds it.
    // canceled: the host end-stream shortcut dropped the task.
    bool (*run_mutation)(rust_str_t operation, void *task, void (*run)(void *task, bool canceled));
    // Runs run holding the stream lifecycle gate unless streams are active, returning whether it ran.
    // A probe waits for the gate, a power action doesn't.
    bool (*run_idle)(bool probe, void *context, void (*run)(void *context));
    // Adds a paired client under its display name
    bool (*add_client)(rust_str_t name, rust_str_t cert);
    void (*require_pin)();  ///< null without a tray
    bool (*has_session)(rust_str_t client);  ///< an RTSP session
    // Returns how many of the client's sessions now stream at the bitrate
    int (*set_bitrate)(rust_str_t client, int kbps);
    bool (*sleep_supported)();
    bool (*sleep)();
    // UTF-8 text, else every format as platf::get_clipboard_formats encodes them
    void (*get_clipboard)(bool formats, void *context, rust_write_bytes_t write);
    std::uint32_t (*get_clipboard_sequence)();
    bool (*set_clipboard)(bool formats, rust_str_t content);
    bool (*windows_supported)();
    // Passes a PNG, nothing if there's none
    void (*get_window_icon)(std::uint64_t handle, void *context, rust_write_bytes_t write);
    bool (*get_launchable_icon)(rust_str_t key, void *context, rust_write_bytes_t write);
    rust_webui_query_t desk;  ///< host windows, desks, the launcher and the keyboard language
  };

  // Before the servers start; cert_pem and key_pem are the server's identity
  void rust_nvhttp_init(const rust_nvhttp_platform_t *platform, const char *cert_pem, const char *key_pem);

  // These answer an nvhttp request, closing its connection.
  // tree is a JSON object like {"root": {"<xmlattr>": {...}, ...}}, answered as GameStream XML.
  // A nonzero resume_trace logs the write as that Resume trace.
  void rust_nvhttp_reply(rust_http_request_t *request, const char *tree, std::uint64_t resume_trace);
  // state: the serverinfo fields that aren't fixed, and identity and encoder capabilities
  void rust_nvhttp_serverinfo(rust_http_request_t *request, const char *state);
  // state: {hdr, client, game: {id, owner, generation, app?: {id, uuid, title, art_version}}}
  void rust_nvhttp_applist(rust_http_request_t *request, const char *state);
  // id is util::from_view(id_text)
  void rust_nvhttp_appasset(rust_http_request_t *request, const char *id_text, std::int32_t id, const char *uuid, std::int32_t running_app_id);

  // The launch session Rust built; strings borrow it for the call
  struct rust_launch_session_t {
    std::uint32_t id;
    std::uint8_t role;
    std::uint64_t role_generation;
    rust_str_t unique_id;
    rust_str_t client_uuid;
    rust_str_t client_name;
    rust_str_t device_name;
    rust_str_t monitor_profile_uuid;
    rust_str_t remote_capture_output;  ///< null data without one
    bool rtsp_encrypted;
    rust_str_t rtsp_source_address;
    rust_str_t gcm_key;
    std::uint8_t iv[16];
    rust_str_t av_ping_payload;
    std::uint32_t control_connect_data;
    bool host_audio;
    bool continuous_audio;
    int surround_info;
    rust_str_t surround_params;
    int width;
    int height;
    int fps;
    int override_width;  ///< 0 without a resolution override
    int override_height;
    bool client_display_mode_override;
    std::uint32_t client_display_refresh_millihz;
    int gcmap;
    bool gcpersist;
    int guide_button_key;
    int guide_button_controller;
    int playstation_gamepad_mask;
    bool enable_hdr;
    bool prefer_sdr_10bit;
    bool force_sdr;
    bool enable_sops;
    bool client_vrr_requested;
    bool hide_cursor;
    bool efficient_encoding;
    bool quiet_idle;
    rust_str_t desk_display;
    bool desk_audio;
    bool secondary_game_client;
    bool virtual_display;
    std::uint8_t virtual_display_guid_bytes[16];
    std::uint64_t normal_vdd_identity_token;
    rust_str_t normal_vdd_owner_uuid;
    bool display_config_preapplied;
    bool display_config_preapply_attempted;
    bool gen1_framegen_fix;
    bool gen2_framegen_fix;
    bool frame_generation_enabled;
    bool lossless_scaling_framegen;
    rust_str_t frame_generation_provider;
    int lossless_scaling_target_fps;  ///< 0 without one
    int lossless_scaling_rtss_limit;
    int framegen_refresh_rate;
    std::uint32_t framegen_refresh_millihz;
    int framegen_refresh_multiplier;
    bool framegen_fixed_refresh;
  };

  // A hold a pending launch passes on to its capture
  struct rust_launch_hold_t;
  void rust_launch_hold_free(rust_launch_hold_t *hold);

  struct rust_launch_active_game_t {
    bool has_active_app;
    std::uint64_t generation;  ///< the launch start in nanoseconds, 0 without an app
    std::uint64_t normal_vdd_identity_token;
  };

  struct rust_launch_monitor_state_t {
    bool accepted;
    bool ready;
    bool retryable;
    bool hdr_enabled;
  };

  struct rust_launch_reservation_t {
    bool accepted;
    bool newly_reserved;
    std::uint64_t token;
  };

  // Called on the route worker with the stream lifecycle gate held. JSON objects of config
  // overrides map raw config keys to values.
  struct rust_launch_platform_t {
    // Writes the client UUID
    void (*get_active_game)(rust_launch_active_game_t *game, void *context, rust_write_bytes_t write);
    int (*get_current_app_id)();
    // Writes {id, uuid, name, cmd, virtual_screen, remote_monitor_profile, prefer_10bit_sdr?, gen1_framegen_fix,
    // gen2_framegen_fix, frame_generation_enabled, lossless_scaling_framegen, lossless_scaling_target_fps?,
    // lossless_scaling_rtss_limit?, frame_generation_provider, virtual_display_mode?, virtual_display_layout?,
    // dd_configuration_option?, output_name_override?, config_overrides}
    bool (*resolve_app)(rust_str_t id, rust_str_t uuid, void *context, rust_write_bytes_t write);
    // proc::proc.execute with the config read gate held: 0 or an HTTP status
    int (*execute)(int app_id, const rust_launch_session_t *session);
    void (*terminate_app)(bool config_read_gate_held);
    // Writes {sunshine_name, output_name, virtual_display_mode, virtual_display_layout, configuration_option,
    // hdr_request_override, virtual_display_scale_percent, config_revert_on_disconnect, terminate_on_first_request,
    // confirm_app_replacement, refresh_multiplier, fixed_refresh_millihz, vrr_fixed_refresh_millihz, rtx_hdr,
    // windows_build?}
    void (*get_config)(void *context, rust_write_bytes_t write);
    // Merges a JSON array of override objects in order
    void (*merge_overrides)(rust_str_t layers, void *context, rust_write_bytes_t write);
    bool (*are_overrides_compatible)(rust_str_t overrides);
    void (*get_runtime_overrides)(void *context, rust_write_bytes_t write);
    void (*set_runtime_overrides)(rust_str_t overrides);
    // config::apply_config_now; capture runs before a display mutation, context null without it
    void (*apply_config)(void *context, void (*capture)(void *context));
    void (*mark_deferred_reload)();
    void *(*enter_apply_gate)();
    void (*leave_apply_gate)(void *gate);
    void (*record_active_adapter_config)();
    void (*set_output_override)(const char *output);  ///< null clears it
    bool (*get_output_override)(void *context, rust_write_bytes_t write);
    void (*get_active_output)(void *context, rust_write_bytes_t write);
    void (*get_guide_button)(rust_str_t app_overrides, rust_str_t client_overrides, int *key, int *controller);
    bool (*has_stream_activity)(bool expire_pending);
    bool (*disconnect_game_sessions)();
    void (*release_terminated_game_displays)();
    bool (*disconnect_role)(rust_str_t client, std::uint8_t role, std::uint64_t generation);
    // Copies the session and takes the holds (null without one); false when the pending admission rejects it
    bool (*raise)(const rust_launch_session_t *session, rust_launch_hold_t *audio, rust_launch_hold_t *power);
    void (*arm_shared_runtime_cleanup)(const std::uint8_t *guid);
    void (*set_vulkan_hdr_pending)(bool active);
    // remote_session::activate_or_resume_monitor: writes the output, then the error
    void (*activate_monitor)(rust_str_t client, rust_str_t label, rust_str_t mode, bool hdr, std::uint64_t generation, rust_launch_monitor_state_t *state, void *context, rust_write_bytes_t write);
    bool (*release_monitor)(rust_str_t client, std::uint64_t generation, rust_str_t reason);
    void (*cleanup_idle_display)();
    void *(*enter_activity)();  ///< null when host end-stream cleanup runs
    void (*leave_activity)(void *activity);
    int (*get_encryption_mode)(rust_str_t address);
    // address:port of the RTSP setup on the local address
    void (*get_rtsp_address)(rust_str_t local, void *context, rust_write_bytes_t write);
    // platf::display_names(), one write each
    void (*get_capture_outputs)(void *context, rust_write_bytes_t write);
    bool (*probe_encoders)();  ///< true if it failed
    bool (*has_successful_encoder_probe)();
    bool (*is_virtual_display_ready)();
    void (*reserve_identity)(rust_str_t client, rust_str_t name, int width, int height, int fps, bool hdr, rust_launch_reservation_t *reservation);
    bool (*rollback_identity)(rust_str_t client, std::uint64_t token);
    // Managed client identities, else protected Remote Monitor clients, one write each
    void (*get_topology_clients)(bool managed, void *context, rust_write_bytes_t write);
    bool (*reapply_topology)();
    bool (*is_generic_cleanup_allowed)();
    void (*refresh_monitor_baseline)(bool extend_active_stream);
#ifdef _WIN32
    struct {
      void *(*reserve_cleanup)();
      void (*release_cleanup)(void *reservation);
      void (*cancel_paused_display_cleanup)();
      bool (*get_active_display_name)(rust_str_t device_id, void *context, rust_write_bytes_t write);
      std::uint8_t (*get_output_state)(rust_str_t output);  ///< display_device::output_state_e
      // Writes {device_id: [numerator, denominator]} of the physical outputs, nothing without them
      void (*get_refresh_rates)(void *context, rust_write_bytes_t write);
      bool (*is_helper_session_available)();
      std::uint64_t (*set_adapter_hint)();  ///< 0 when the adapter couldn't be resolved
      void (*mark_adapter_hint_ready)(std::uint64_t lease);
      void (*clear_adapter_hint)(std::uint64_t lease);
      int (*ensure_driver)();  ///< VDISPLAY::DRIVER_STATUS after opening the driver unless it's ready
      void (*get_shared_guid)(void *context, rust_write_bytes_t write);
      void (*set_shared_guid)(rust_str_t guid);  ///< persisted
      bool (*does_render_adapter_match)(const std::uint8_t *guid, rust_str_t context);
      bool (*should_auto_enable_virtual_display)();
      void (*set_client_scale_percent)(int percent);
      std::uint64_t (*set_output_override_lease)(const char *output);
      void (*clear_output_override_lease)(std::uint64_t lease);
      void (*request_capture_reinit)();
    } windows;
#endif
  };

  void rust_launch_init(const rust_launch_platform_t *platform);
  struct rust_stream_request_t {
    rust_str_t query;
    std::uint64_t grant;
    rust_str_t local_address;
    rust_str_t remote_address;
  };
  // /launch or /resume, answering the request
  void rust_launch_start_stream(rust_http_request_t *request, const rust_stream_request_t *stream, bool resume, int current_appid, std::uint64_t trace_id);
  // The Remote Input transport of the generation is gone
  void rust_launch_notify_input_lost(const char *client, std::uint64_t generation);

  void rust_remote_clear_confirmation(bool replacement, const char *client);
  bool rust_remote_has_owners();
  bool rust_remote_get_owner_generation(const char *client, std::uint8_t role, std::uint64_t *generation);
  bool rust_remote_forget_owner(const char *client, std::uint8_t role, std::uint64_t generation);
  // Also clears its app replacement confirmation
  void rust_remote_forget_client(const char *client);
  // Forgets the monitor owners whose display isn't accepted
  void rust_remote_reconcile_monitor_owners(bool (*accepted)(rust_str_t client, std::uint64_t generation));

  struct rust_rtsp_launch_t {
    void *handle;  ///< passed back to the callbacks until released
    const std::uint8_t *key;  ///< 16 bytes, null for plaintext RTSP
    rust_str_t ping_payload;
    std::uint32_t connect_data;
  };

  struct rust_rtsp_description_t {
    rust_str_t audio_codec_offer;
    std::uint32_t feature_flags;
    int encryption_mode;
    bool ref_frame_invalidation;
    int hevc_mode;
    int av1_mode;
    int pyrowave_mode;
    rust_str_t surround_params;
  };

  struct rust_rtsp_announce_t {
    int audio_channels;
    int audio_mask;
    int audio_packet_duration;
    bool audio_high_quality;
    int control_protocol_type;
    int packet_size;
    int min_required_fec_packets;
    int ml_feature_flags;
    int audio_qos_type;
    int video_qos_type;
    std::uint32_t encryption_flags_enabled;
    int width;
    int height;
    int framerate;
    int encoding_framerate;
    int framerate_x100;
    int bitrate;
    int slices_per_frame;
    int num_ref_frames;
    int encoder_csc_mode;
    int video_format;
    int dynamic_range;
    int chroma_sampling_type;
    int enable_intra_refresh;
    std::int64_t configured_bitrate_kbps;
    rust_str_t audio_codec_accept;
    bool pyrowave_has_features;
    std::uint32_t pyrowave_features;
    bool pyrowave_adaptive_fec;
    std::uint64_t pyrowave_peer_link_bps;
    std::uint64_t pyrowave_peer_pace_bps;
  };

  struct rust_rtsp_reply_t;

  // Called on the RTSP thread. Strings passed in are valid during the call, the ones passed
  // back must stay valid until the launch is released.
  struct rust_rtsp_callbacks_t {
    void *context;
    // Passes the pending launches a connection from address may belong to
    void (*route)(void *context, rust_str_t address, void *candidates, void (*add)(void *candidates, const rust_rtsp_launch_t *launch));
    void (*release)(void *context, void *launch);
    rust_rtsp_description_t (*describe)(void *context, void *launch, rust_str_t address);
    // Takes reply and answers it from any thread
    void (*announce)(void *context, void *launch, const rust_rtsp_announce_t *request, rust_str_t remote_address, rust_str_t local_address, rust_rtsp_reply_t *reply);
  };

  void *rust_rtsp_serve(const char *address, std::uint16_t port, std::uint16_t video_port, std::uint16_t audio_port, std::uint16_t control_port, rust_rtsp_callbacks_t callbacks);
  // Only the first reply is sent. audio_codec is the X-SS-Audio-Codec header, or null for none.
  void rust_rtsp_reply(rust_rtsp_reply_t *reply, std::uint16_t status, const char *audio_codec);
  // Closes the connection if it wasn't answered
  void rust_rtsp_reply_free(rust_rtsp_reply_t *reply);

  struct rust_apps_platform_t {
    // Passes the path a configured image is served from, false for the default image
    bool (*validate_image)(rust_str_t path, void *context, rust_write_bytes_t write);
    // Passes the SHA-256 of an image file in hex
    bool (*hash_image)(rust_str_t path, void *context, rust_write_bytes_t write);
    // Passes the key the web UI caches a configured image under
    void (*version_image)(rust_str_t path, rust_str_t art_version, void *context, rust_write_bytes_t write);
    // Passes a configured image, false if it isn't a readable PNG
    bool (*read_image)(rust_str_t path, void *context, rust_write_bytes_t write);
    // Locks or unlocks the apps file for this thread, recursively
    void (*lock_file)(bool lock);
    // Reloads the apps file, now or once the stream lifecycle allows it
    void (*refresh)();
    // Applies the saved app's live overrides to the session running it
    void (*apply_live_overrides)(rust_str_t uuid);
  };

  struct rust_state_paths_t {
    const char *sunshine;
    const char *vibeshine;
    const char *credentials;
  };

  // Callers hold statefile::state_mutex() around rust_state_* calls and rust_clients_load, _save, _add and _set.
  // Returns statefile::json_load_result_e and passes the JSON, an empty object unless loaded.
  int rust_state_load(const rust_state_paths_t *paths, const char *path, bool for_update, void *context, rust_write_bytes_t write);
  const char *rust_state_write(const rust_state_paths_t *paths, const char *path, const char *json);
  bool rust_state_recover_credentials(const rust_state_paths_t *paths);
  void rust_state_migrate_recent_keys(const rust_state_paths_t *paths);
  bool rust_state_check_primary(const char *json);

  // Null paths mean FRESH_STATE: nothing is persisted. Clients are JSON records.
  // 0 if the state is unavailable, 1 if loaded, 2 if a new profile got a new host identity
  int rust_clients_load(const rust_state_paths_t *paths, bool credentials_created, void *unique_id, void *layout, rust_write_bytes_t write);
  bool rust_clients_save(const rust_state_paths_t *paths);
  bool rust_clients_add(const rust_state_paths_t *paths, const char *name, const char *cert);
  // -1 if refused or unknown, else whether it was saved
  int rust_clients_set(const rust_state_paths_t *paths, const char *uuid, const char *field, bool value, bool *previous);
  bool rust_clients_update(const char *uuid, const char *patch);
  bool rust_clients_remove(const rust_state_paths_t *paths, const char *uuid);
  // Passes the removed UUIDs
  bool rust_clients_clear(const rust_state_paths_t *paths, void *context, rust_write_bytes_t write);
  void rust_clients_list(void *context, rust_write_bytes_t write);
  void rust_clients_get_layout(void *context, rust_write_bytes_t write);
  void rust_clients_set_layout(const char *layout);
  // grant identifies the authorization until the client is disabled or unpaired
  bool rust_clients_resolve(std::uint64_t grant, void *context, rust_write_bytes_t write);

  void rust_apps_init(const rust_apps_platform_t *platform);
  // Callers hold statefile::state_mutex() after statefile::migrate_recent_state_keys(). settings is
  // {path, prep_cmds, legacy_auto_detect}. Publishes the apps and passes {env, apps}, the apps shaped like proc::ctx_t.
  bool rust_apps_load(const rust_state_paths_t *paths, const char *settings, void *context, rust_write_bytes_t write);

  struct rust_web_file_t {
    rust_str_t path;
    rust_str_t data;
  };

  struct rust_webui_platform_t {
    const rust_web_file_t *files;  ///< the built web UI, sorted by path
    std::size_t file_count;
    void (*lock_state)(bool lock);  ///< statefile::state_mutex()
    bool (*remote_allowed)(rust_str_t address);
    void (*restart)();
    // Passes the paired clients as JSON
    void (*list_clients)(void *context, rust_write_bytes_t write);
    bool (*unpair_client)(rust_str_t uuid);
    bool (*unpair_all_clients)();
    bool (*disconnect_client)(rust_str_t uuid);
    rust_str_t config_file;
    rust_str_t appdata;
    rust_str_t build[5];  ///< version, commit, prerelease, branch, release date
    // Applies the saved settings now if hot or nothing streams, else once the streams end.
    // Returns whether they were applied now.
    bool (*apply_config)(bool hot);
    void (*set_vulkan_hdr_layer)(bool enabled);  ///< null off Windows
    // Sets enabled or an allow_* grant of a paired client, returning whether it was saved
    bool (*set_client_flag)(rust_str_t uuid, rust_str_t field, bool value);
    rust_webui_query_t update_client;  ///< {uuid, hdr_profile} or {uuid, device: the update_device_info arguments}
    rust_webui_query_t list_logs;  ///< {export}: {current, directory, recent}, flushed for an export
    rust_webui_query_t get_history;  ///< {path, status}: the database the history reads, empty if none
    int (*delete_history_session)(rust_str_t uuid);  ///< session_history::delete_result_e
    rust_webui_query_t get_metadata;
    rust_webui_query_t get_session_status;
    rust_webui_query_t get_host_stats;
    rust_webui_query_t get_host_info;
    rust_webui_query_t list_rtsp_sessions;
    rust_webui_query_t list_active_sessions;
    rust_webui_query_t close_app;
    rust_webui_query_t list_display_devices;
    rust_webui_query_t reset_display_persistence;
    rust_webui_query_t get_display_layout;
    rust_webui_query_t set_display_layout;
    // The rest are null where the platform lacks them
    rust_webui_query_t update_rtx_hdr_live;  ///< {uuid, overrides}
    rust_webui_query_t terminate_virtual_display;
    // {enabled, configured_provider, active_provider, nvidia_available, nvcp_ready, disable_vsync}
    rust_webui_query_t get_frame_limiter_state;
    // {user_roaming, user_local}: the active user's app data, {appdata, local_appdata, common_appdata}:
    // this process's, {temp, system, windows}: its directories, and drives
    rust_webui_query_t get_folders;
    rust_webui_query_t get_golden_display;  ///< {maintenance_available, restore_task_state, streaming}
    rust_webui_query_t export_golden;
    rust_webui_query_t get_edid_refresh;
    rust_webui_query_t get_vigem_health;
    rust_webui_query_t get_vulkan_hdr_layer;
    rust_webui_query_t register_vulkan_hdr_layer;
    rust_webui_query_t get_vigembus;
    rust_webui_query_t install_vigembus;
    rust_webui_query_t get_service_startup;
    rust_webui_query_t set_service_startup;
    // Converts an image file to a 96 DPI PNG
    bool (*convert_to_png)(rust_str_t source, rust_str_t destination);
  };

  void rust_webui_init(const rust_webui_platform_t *platform);

  // Apply the Steam or Lutris settings of the last config resolve and sync the catalog once
  void rust_steam_apply();
  void rust_lutris_apply();
  // Start or stop polling the catalog for changes
  void rust_steam_start();
  void rust_steam_stop();
  void rust_lutris_start();
  void rust_lutris_stop();
  // Writes {roots, games: [{app_id, installed, name, install_dir, library_path, proton_path, launch_os, working_dir,
  // command, broker_command}]}: the default Steam roots and their installed games with their direct and broker commands
  void rust_steam_discover(void *context, rust_write_bytes_t write);
  // Writes the command asking the Steam client to launch the app, empty for an invalid ID
  void rust_steam_launch_command(const char *app_id, void *context, rust_write_bytes_t write);
  // Writes the machine-host command delegating a direct launch to the desktop session, empty for an invalid policy:
  // {provider, limit_millihz, preset, always_show_graph, limiter_method, smooth_motion, smooth_motion_graphics_queue,
  // hdr, wayland_hdr_compatibility, proton_dualsense_compatibility, playstation_controller_attached}
  void rust_steam_session_launch_command(std::uint32_t app_id, const char *policy, void *context, rust_write_bytes_t write);
  // Write the session broker's arguments as a JSON array, false if the command isn't a canonical one
  bool rust_steam_session_launch_arguments(const char *command, void *context, rust_write_bytes_t write);
  bool rust_lutris_session_launch_arguments(const char *command, bool wayland_hdr_compatibility, void *context, rust_write_bytes_t write);
  // Writes the install directory of a "steam" or "lutris" game, empty if not found
  void rust_provider_get_directory(const char *provider, std::uint64_t id, void *context, rust_write_bytes_t write);
  // The session's catalog scanner: provider [id]
  int rust_provider_scan(int argc, const char *const *argv);
  // Loads the web UI tokens and serves the web UI until stopped, null if it can't
  void *rust_webui_start(const char *address, std::uint16_t port, const char *cert_pem, const char *key_pem);
  // Callers hold statefile::state_mutex() around rust_webui_load_credentials and _save_credentials.
  // False if the credentials file can't be used.
  bool rust_webui_load_credentials();
  bool rust_webui_save_credentials(const char *username, const char *password);
  // Passes a session for a paired client relaying to the web UI, false without credentials
  bool rust_webui_get_relay_token(const char *client_uuid, const char *client_name, void *context, rust_write_bytes_t write);

  // Passes the settings of sunshine.conf text as a JSON object
  void rust_config_parse(const std::uint8_t *text, std::size_t length, void *context, rust_write_bytes_t write);
  // Takes {vars, nvhttp, appdata, host_name, gamepads, default_gamepad, min_log_level} and passes
  // the effective settings, shaped like the config:: structs.
  const char *rust_config_resolve(const char *input, void *context, rust_write_bytes_t write);
  // Logs the settings of the last rust_config_resolve again
  void rust_config_log_settings();
  // body is a JSON object; a patch merges into the file instead of replacing it
  const char *rust_config_save(const char *path, const char *body, bool patch);
  int rust_config_parse_int(const char *value);
  bool rust_config_parse_bool(const char *value);

  struct rust_stream_t;
  struct rust_stream_session_t;

  enum class rust_stream_event_e : int {
    connected,  ///< data: the local address of the control connection
    disconnected,
    stop,
    request_idr,
    invalidate_ref_frames,  ///< first, last
    loss,  ///< first: the frames lost
    input,  ///< data: the decrypted input packet
    ended,  ///< the stopped session left the control stream
    shutdown,  ///< the control stream ended with the session still on it
  };

  struct rust_stream_event_t {
    rust_stream_event_e type;
    std::int64_t first;
    std::int64_t last;
    rust_str_t data;
  };

  // Called on the control thread, which alone may call rust_stream_control_*.
  struct rust_stream_callbacks_t {
    void *context;
    // Returns how long to wait for control traffic in ms, or -1 to end the control stream
    int (*tick)(void *context, bool peers_disconnecting);
    void (*event)(void *context, void *session, const rust_stream_event_t *event);
  };

  struct rust_stream_video_config_t {
    int packet_size;
    int min_required_fec_packets;
    int framerate;
    bool pyrowave;
    int fec_percentage;
    int pyrowave_critical_fec_percentage;
    int max_batch_size_kb;
    bool pacing_batch_demand_limit;
    bool adaptive_pacing;
    std::uint64_t pyrowave_peer_link_bps;
    std::uint64_t pyrowave_peer_pace_bps;
    // Called on the video broadcast thread: the speed of the wired link the video goes out on, or 0
    std::uint64_t (*route)(void *session, std::uint64_t *interface_id, void *context, rust_write_bytes_t write_alias);
    // Writes a record to the DRM timing trace, null for none
    void (*trace)(const char *record, std::size_t length);
  };

  struct rust_stream_session_config_t {
    const std::uint8_t *key;  ///< 16 bytes
    const std::uint8_t *iv;  ///< 16 bytes
    rust_str_t ping_payload;
    rust_str_t peer_address;
    std::uint32_t connect_data;
    int control_protocol_type;
    std::uint32_t encryption_flags;
    int ml_feature_flags;
    std::uint32_t audio_packet_duration;
    std::uint32_t ping_timeout_ms;
    std::uint32_t peer_timeout_ms;
    rust_stream_video_config_t video;
  };

  struct rust_video_replacement_t {
    rust_str_t old;
    rust_str_t replacement;
  };

  // Times are steady_clock nanoseconds since its epoch, 0 for none
  struct rust_video_frame_t {
    const std::uint8_t *data;
    std::size_t length;
    const rust_video_replacement_t *replacements;  ///< applied to IDR frames
    std::size_t replacement_count;
    std::int64_t index;
    bool idr;
    bool after_ref_frame_invalidation;
    int bitrate_kbps;
    std::size_t pyrowave_critical_bytes;
    int pyrowave_detail_fec_percentage;
    std::size_t pyrowave_frame_wire_budget;
    std::int64_t now;
    std::int64_t epoch;  ///< RTP timestamp 0
    std::int64_t enqueued;
    std::int64_t captured;
    std::int64_t processed;
  };

  struct rust_stream_video_stats_t {
    std::uint64_t frames_sent;
    std::uint64_t packets_sent;
    std::uint64_t bytes_sent;
    std::uint32_t encode_latency_us10;
    std::int64_t last_frame_index;
  };

  // Binds the control, video and audio ports; null on failure
  rust_stream_t *rust_stream_bind(const char *address, std::uint16_t control_port, std::uint16_t video_port, std::uint16_t audio_port);
  void rust_stream_free(rust_stream_t *stream);
  std::uintptr_t rust_stream_socket(const rust_stream_t *stream, bool video);
  void rust_stream_run_control(const rust_stream_t *stream, rust_stream_callbacks_t callbacks);
  // Matches video and audio pings to sessions until rust_stream_stop_receiving
  void rust_stream_receive(const rust_stream_t *stream);
  void rust_stream_stop_receiving(const rust_stream_t *stream);
  rust_stream_session_t *rust_stream_session_new(const rust_stream_t *stream, const rust_stream_session_config_t *config, void *session);
  void rust_stream_session_free(rust_stream_session_t *session);
  // The control thread sends graceful stops a termination before it disconnects
  void rust_stream_session_stop(const rust_stream_session_t *session, bool graceful);
  // Passes the address the first ping came from
  bool rust_stream_wait_ping(const rust_stream_session_t *session, bool video, std::uint32_t timeout_ms, void *context, rust_write_bytes_t write_address, std::uint16_t *port);
  bool rust_stream_control_send(const rust_stream_session_t *session, const std::uint8_t *plaintext, std::size_t length, bool haptics);
  std::uint32_t rust_stream_control_rtt(const rust_stream_session_t *session);
  // Packetizes, protects, encrypts and paces the frame out; data is borrowed for the call only
  void rust_stream_send_video(const rust_stream_session_t *session, const rust_video_frame_t *frame);
  void rust_stream_video_stats(const rust_stream_session_t *session, rust_stream_video_stats_t *stats);

  struct rust_audio_config_t {
    int channels;
    int packet_duration;
    bool high_quality;
    bool host_audio;
    bool continuous;
    int custom_streams;  ///< 0 unless the client's surround params apply
    int custom_coupled_streams;
    std::uint8_t custom_mapping[8];
    int codec;  ///< audio::dolby_codec_e
    int dolby_bitrate_kbps;
  };

  struct rust_audio_settings_t {
    bool stream;
    rust_str_t sink;
    rust_str_t virtual_sink;
    bool sink_capture_only;
  };

  // control is a platf::audio_control_t, microphone a platf::mic_t. Called on the audio threads.
  struct rust_audio_platform_t {
    void *(*create_control)();
    void (*free_control)(void *control);
    // Adds the host sink, then the virtual stereo, 5.1 and 7.1 sinks if there are any
    bool (*sink_info)(void *control, void *context, void (*add)(void *context, rust_str_t sink));
    int (*set_sink)(void *control, rust_str_t sink, bool capture_only);
    void (*restore_sink)(void *control, rust_str_t sink);
    void *(*open_microphone)(void *control, const std::uint8_t *mapping, int channels, std::uint32_t sample_rate, std::uint32_t frame_size, bool continuous, bool host_audio);
    // Returns a platf::capture_e and on success points samples at a frame valid until the next call
    int (*sample)(void *microphone, const float **samples);
    void (*free_microphone)(void *microphone);
    bool (*app_active)();
    void (*raise_thread_priority)(bool critical);
    void *(*open_dolby)(bool eac3, std::int64_t bitrate, int channels);
    // Returns the packet length, or -1
    int (*encode_dolby)(void *encoder, const float *samples, std::size_t count, std::uint8_t *packet, std::size_t capacity);
    void (*free_dolby)(void *encoder);
  };

  void rust_audio_init(const rust_audio_platform_t *platform);
  // Captures, encodes and sends the session's audio until wait_shutdown, which waits up to timeout_ms
  // (-1 for ever) for the session to shut down, returns true
  void rust_audio_capture(const rust_stream_session_t *session, const rust_audio_config_t *config, const rust_audio_settings_t *settings, void *context, bool (*wait_shutdown)(void *context, std::int64_t timeout_ms));
  // Keeps the host's audio state until released, null if there's no audio
  void *rust_audio_hold();
  void rust_audio_release(void *hold);
  void rust_audio_handle_app_start();
  // Restores the audio state retained for the app
  void rust_audio_handle_app_termination();

  struct rust_process_stop_t {
    std::size_t terminate_sent;
    std::size_t kill_sent;
    std::size_t skipped;
    bool complete;
  };
  struct rust_process_state_t {
    bool placebo;
    bool tracked;  ///< the game's processes were found
    std::uint32_t pid;  ///< of the app's command, 0 for none
  };
  // Called with the stream lifecycle lock held. A child is a bp::child the platform made.
  struct rust_process_platform_t {
    bool (*find_working_directory)(rust_str_t cmd, void *context, rust_write_bytes_t write);
    // Returns the child also when it couldn't start: then error is 1 for a denied permission, else 2
    void *(*spawn)(rust_str_t cmd, rust_str_t working_dir, bool elevated, bool app, int *error, void *context, rust_write_bytes_t write_error);
    bool (*wait)(void *child, int *exit_code, void *context, rust_write_bytes_t write_error);
    bool (*running)(void *child);
    std::int64_t (*native_exit_code)(void *child);
    // 0 for a child that didn't start
    std::uint32_t (*pid)(void *child);
    void (*release)(void *child, bool detach);
    bool (*group_running)();
    bool (*request_group_exit)();
    void (*terminate_group)();
    void (*reset_group)(bool keep_processes);
    // launcher picks the launcher tracker instead of the game one
    bool (*begin_tracking)(bool launcher, const rust_str_t *dirs, std::size_t count, bool adopt_existing);
    // 0 if associated, 2 if not because the processes were unavailable, else 1
    int (*finish_tracking)(bool launcher, std::size_t *processes);
    bool (*tracked_alive)(bool launcher);
    void (*clear_tracking)(bool launcher);
    // False if no game process is tracked
    bool (*stop_tracked)(std::uint64_t grace_ms, rust_process_stop_t *result);
    bool (*path_is_within)(rust_str_t path, rust_str_t directory);
    bool (*shows_windows)(rust_str_t directory);
    void (*start_focus)(rust_str_t kind, rust_str_t id, const rust_str_t *dirs, std::size_t count);
    bool (*shutdown_requested)();
  };
  void rust_process_init(const rust_process_platform_t *platform);
  // Takes the app to launch as JSON: {name, cmd, working_dir, elevated, auto_detach, wait_all, exit_timeout,
  // prep_cmds, detached, game_paths, steam_id, steam_install_dir, lutris_id, lutris_directory, lossless},
  // lossless being Lossless Scaling's options (Windows)
  void rust_process_prepare(const char *app);
  // Runs the prep commands, then the detached ones and the app's
  bool rust_process_launch();
  // 0 while the app runs, 1 if it ended and needs terminating, 2 if nothing runs
  int rust_process_poll(int app_id);
  // Ends the app's processes unless kept running, then undoes the prep commands
  void rust_process_terminate(bool keep_app_running);
  rust_process_state_t rust_process_get_state();
  // An observed exact display target's mode
  struct rust_display_mode_t {
    int width;
    int height;
    std::uint32_t refresh_millihz;
    bool hdr;
  };

#ifdef _WIN32
  // Stops watching for the game and restores Lossless Scaling's profile
  void rust_lossless_stop();
  // The Lossless Scaling executable: the configured one, else the first found
  bool rust_lossless_resolve_executable(const char *configured, void *context, rust_write_bytes_t write);

  // Launches the command as the console user, hidden and outside our job; null on failure
  void rust_rtss_init(void *(*launch)(rust_str_t cmd, rust_str_t working_dir));
  // 0 if another limiter may be used, 1 if applied, 2 if RTSS may still limit without the
  // requested rate confirmed, so no other limiter may be enabled
  std::uint8_t rust_rtss_streaming_start(bool enabled, const char *frame_limit_type, int numerator, int denominator);
  // Restores the settings changed at stream start; keeping RTSS running suits pause/resume
  void rust_rtss_streaming_stop(bool keep_process_running);
  // Resolves a recovery snapshot of an earlier stream; true if RTSS must stay the only limiter
  bool rust_rtss_audit_pending_recovery();
  // Whether the latest stream start abandoned the RTSS hooks after their deadline
  bool rust_rtss_hooks_stalled();
  // Starts RTSS ahead of a game launch so its hooks attach before the game starts
  bool rust_rtss_warm_up();
  bool rust_rtss_is_configured();
  bool rust_rtss_process_running();

  // A Rust stop request lent for one call; null cancelled when it never stops
  struct rust_cancel_t {
    const void *context;
    bool (*cancelled)(const void *context);
  };

  // The display mutation scope, closed while the display helper is borrowed; null when closed
  void *rust_display_mutation_enter(bool wait, rust_cancel_t cancel);
  void rust_display_mutation_leave(void *scope);

  // Deadlines are the nanoseconds left, negative for none
  void rust_display_helper_init(bool (*shutdown_requested)());

  struct rust_display_host_t {
    // No stream, launch, startup, teardown, capture, app, remote role or managed client owns a
    // display; called under the stream lifecycle lock
    bool (*are_owners_clear)();
    // nvhttp::stream_lifecycle_mutex
    bool (*try_lock_lifecycle)();
    void (*unlock_lifecycle)();
    // stream::session::running_sessions != 0
    bool (*is_streaming)();
    // RTSP sessions, without reaping the stopping ones
    bool (*has_sessions)();
    bool (*is_app_running)();
    // remote_display_topology: generic virtual display cleanup allowed
    bool (*is_cleanup_allowed)();
    bool (*is_physical_restore_allowed)();
    void (*defer_revert)();
    void (*clear_deferred_revert)();
    bool (*is_lock_screen_active)();
    void (*remember_virtual_display)(const char *device_id);
    // The remembered virtual display device IDs, one write each
    void (*get_virtual_displays)(void *context, rust_write_bytes_t write);
  };

  void rust_display_host_init(rust_display_host_t host);
  struct rust_display_request_host_t {
    // VDISPLAY::resolveActiveVirtualDisplayDeviceIdForStableId without the generic fallback
    bool (*resolve_stable_device_id)(const char *stable_id, const char *preferred_output, const char *client_name, void *context, rust_write_bytes_t write);
    // remote_display_topology managed client identities, one write each
    void (*get_managed_clients)(void *context, rust_write_bytes_t write);
    // V-Sync is disabled without NVIDIA Control Panel frame limiting
    bool (*is_best_effort_refresh)();
    // remote_display_topology::coordinator_t::saved_stream_placement of a node and the live
    // nodes as JSON; writes {"position": {"x", "y"} or null, "primary": bool}
    void (*get_saved_placement)(const char *target, const char *nodes, void *context, rust_write_bytes_t write);
  };

  void rust_display_request_init(rust_display_request_host_t host);
  // An existing output a Remote Monitor can borrow, held until rust_display_borrow_release; writes
  // its capture output. get_capture_outputs writes each DXGI output name.
  const void *rust_display_observe_target(bool shared_virtual, const char *device_id, const char *shared_guid, rust_display_mode_t *mode, void (*get_capture_outputs)(void *context, rust_write_bytes_t write), void (*fence_unknown_release)(), void *output, rust_write_bytes_t write);
  // True if the helper accepted the REVERT. Ordinary ones wait until every managed owner released
  // its display; terminal user actions override them. retain_paused_game is only for an idle
  // paused app restoring on disconnect, remove_after_restore for a final ended-app restore.
  bool rust_display_revert(bool prefer_golden, bool override_owners, bool allow_disabled, bool retain_paused_game, bool remove_after_restore);
  // Retries a deferred APPLY once a user session is available; a cancel marks an owned shutdown worker
  bool rust_display_apply_pending(rust_cancel_t cancel);
  bool rust_display_has_pending_apply();
  void rust_display_clear_pending_apply();
  // At launch and resume ingress
  void rust_display_cancel_final_restore_removal();
  // The failed-restore observer, idle until a tracked REVERT
  void rust_display_start_restore_observer();
  void rust_display_stop_restore_observer();
  bool rust_display_export_golden();
  bool rust_display_is_maintenance_available();
  bool rust_display_reset_persistence();
  // INT64_MAX before the first APPLY
  std::int64_t rust_display_get_ms_since_apply();
  // Pings the helper during streams and restarts it when it crashed
  void rust_display_start_watchdog();
  // Forced only for process shutdown or an explicit user-requested restore
  void rust_display_stop_watchdog(bool force);

  struct rust_display_cleanup_t {
    bool virtual_displays_removed;
    // REVERT is asynchronous: dispatch doesn't mean the helper restored the desktop
    bool helper_revert_dispatched;
    // Only by the synchronous database fallback
    bool database_restore_applied;
    // A terminal cleanup saw an active physical output after recovery
    bool physical_display_recovered;
  };

  // Removes the virtual displays (guid's too, if not null), then restores the display
  // configuration if enforced. disengage cancels recovery before ownership admission.
  rust_display_cleanup_t rust_display_cleanup(const char *reason, bool enforce_restore, const struct _GUID *guid, bool disengage);
  // The user's killswitch over every managed owner, the watchdogs' shutdown included
  rust_display_cleanup_t rust_display_terminate_all(const char *reason);
  // Whether a cleanup is removing a virtual display or restoring the topology
  bool rust_display_is_cleanup_in_progress();
  // The active topology without our virtual displays, as JSON groups of device IDs
  void rust_display_get_physical_topology(void *context, rust_write_bytes_t write);
  // {topology, monitor_positions: {id: {x, y}}, primary_device}, primary_device empty if none
  bool rust_display_apply_remote_topology(const char *topology);
  // The EDID refresh validation of the JSON array of target rates; false if no device matches
  bool rust_display_get_framegen_support(const char *device_hint, const char *targets, void *context, rust_write_bytes_t write);

  // Changes only one display's refresh rate
  bool rust_display_helper_set_refresh_rate(const char *device_id, std::uint32_t numerator, std::uint32_t denominator);

  // Borrows the display helper, or reuses the live borrow, and runs observe under it; null unless
  // observe succeeded. fence_unknown closes the target leases for good.
  void rust_display_borrow_release(const void *hold);
  // The devices as libdisplaydevice JSON; false, writing nothing, if the display config query failed
  bool rust_display_enumerate(bool full, bool skip_recovery, void *context, rust_write_bytes_t write);
  // Writes nothing unless the device is active
  bool rust_display_get_display_name(const char *device_id, void *context, rust_write_bytes_t write);
  // Whether the device's active path positively lacks advanced color
  bool rust_display_is_sdr_only(const char *device_id);
  // SDR-only displays count as SDR
  bool rust_display_apply_hdr_state(const char *device_id, bool enabled, bool allow_mutation);
  // Whether the output is one of our or SudoVDA's virtual displays; -1 when unknown
  int rust_vdisplay_is_managed_output(const char *output);
  // Whether the monitor path is one of our virtual displays; only these may get a Windows DPI
  bool rust_vdisplay_is_monitor_path(const wchar_t *path);

  struct rust_display_scale_t {
    bool target_found;
    bool queried;
    bool applied;
    std::uint32_t requested_percent;
    std::uint32_t recommended_percent;
    std::uint32_t previous_percent;
    std::uint32_t current_percent;
    std::uint32_t max_percent;  ///< the largest scale Windows offers for this display
    std::int32_t status;
  };

  // Sets the exact Windows scale of one of our active virtual displays
  rust_display_scale_t rust_vdisplay_set_scale(const wchar_t *monitor_path, std::uint32_t percent);

  struct rust_color_profile_t {
    bool api_available;
    bool target_found;
    bool attempted;
    bool success;
    std::int32_t association_status;  ///< HRESULT
    std::int32_t status;  ///< add: the outcome as a Win32 error
  };

  // Advanced Color associations of the display's default HDR profile
  bool rust_color_profile_get(const wchar_t *monitor_path, bool system_wide, void *context, rust_write_bytes_t write);
  rust_color_profile_t rust_color_profile_add(const wchar_t *monitor_path, const wchar_t *name, bool system_wide);
  rust_color_profile_t rust_color_profile_remove(const wchar_t *monitor_path, const wchar_t *name, bool system_wide);

  // Protected displays outlive streams: only an explicit removal takes them down
  void rust_vdisplay_set_protected(const struct _GUID *guid, const wchar_t *device_name, bool protect);
  bool rust_vdisplay_is_protected(const struct _GUID *guid);
  bool rust_vdisplay_is_protected_name(const wchar_t *device_name);

  struct rust_sudovda_host_t {
    void (*set_driver_status)(int status, int selection);
    int (*get_driver_status)();
    // VDISPLAY::applyConfiguredRenderAdapterPreference
    bool (*apply_render_adapter)(const char *context);
    std::uint32_t (*get_scale_percent)(std::uint32_t width, std::uint32_t height);
    // The vibeshine state's virtual_display_guid
    void (*save_guid)(const char *guid);
  };

  // A std::function<void()>, released by Rust
  struct rust_callback_t {
    void *context;
    void (*call)(void *context);
    void (*release)(void *context);
  };

  // Null strings are absent
  struct rust_vdisplay_display_t {
    const char *display_name;
    const char *device_id;
    const char *client_name;
    const char *monitor_device_path;
    bool reused_existing;
    bool confirmed_active;
    // -1 when direct HDR handling didn't confirm the state
    std::int8_t hdr_enabled;
    // How long ago it was observed active; -1 when it wasn't
    std::int64_t ready_age_ns;
  };

  // Lookups of a driver's displays: ours when sunshine, else SudoVDA's
  // -1 when unknown
  int rust_vdisplay_classify_output(bool sunshine, const char *output);
  bool rust_vdisplay_resolve_device_id(bool sunshine, const char *display_name, void *context, rust_write_bytes_t write);
  bool rust_vdisplay_resolve_device_id_for_client(bool sunshine, const char *client_name, void *context, rust_write_bytes_t write);
  bool rust_vdisplay_resolve_active_device_id(bool sunshine, const char *preferred_output, const char *client_name, bool allow_any, void *context, rust_write_bytes_t write);
  bool rust_vdisplay_resolve_any_device_id(bool sunshine, void *context, rust_write_bytes_t write);
  // Ours only while our driver is installed
  void rust_vdisplay_enumerate(bool sunshine, void *context, void (*write)(void *context, const char *device_name, const char *friendly_name, bool active, int width, int height));
  // The GDI names of the active displays that aren't the driver's, one write each
  void rust_vdisplay_get_physical_names(bool sunshine, void *context, rust_write_bytes_t write);
  void rust_vdisplay_get_cleanup_targets(bool sunshine, void *context, void (*write)(void *context, const struct _GUID *guid, const std::uint8_t *device_id, std::size_t length));
  bool rust_vdisplay_remove_cleanup_target(bool sunshine, const struct _GUID *guid, const char *device_id);
  void rust_vdisplay_restore_hdr_profiles();

  void rust_sudovda_init(rust_sudovda_host_t host);
  // VDISPLAY::DRIVER_STATUS
  int rust_sudovda_open();
  void rust_sudovda_close();
  bool rust_sudovda_ensure_ready();
  // Never repairs a missing device node
  bool rust_sudovda_is_installed();
  // Null when closed; false if it can't be duplicated
  bool rust_sudovda_duplicate_handle(void **handle);
  // Pings the driver while fed or within 30 s of starting; failed runs under the display mutation scope
  bool rust_sudovda_start_watchdog(rust_callback_t failed);
  void rust_sudovda_set_feeding(bool enable);
  bool rust_sudovda_set_render_adapter(const struct _LUID *luid, const wchar_t *name, std::uint64_t dedicated, std::uint64_t shared);
  bool rust_sudovda_render_adapter_matches(const struct _GUID *guid, const struct _LUID *luid, const char *context);
  void rust_sudovda_set_registry_defaults();
  bool rust_sudovda_create(const char *client_uid, const char *client_name, const char *hdr_profile, std::uint32_t width, std::uint32_t height, std::uint32_t fps, std::uint32_t refresh_millihz, const struct _GUID *guid, bool replace_existing, bool preserve_peers, void *context, void (*write)(void *context, const rust_vdisplay_display_t *display));
  bool rust_sudovda_remove(const struct _GUID *guid);
  bool rust_sudovda_remove_all();
  void rust_sudovda_cancel_recovery(const struct _GUID *guid);
  void rust_sudovda_cancel_all_recovery();
  void rust_sudovda_shutdown_recovery();
  void rust_sudovda_join_recovery();
  bool rust_sudovda_resolve_stable_device_id(const struct _GUID *guid, const char *stable_id, void *context, rust_write_bytes_t write);

  struct rust_sunshine_config_t {
    bool permanent_count_configured;
    // Clamped to the driver's maximum
    std::uint32_t permanent_count;
    // As configured: 0 keeps Windows' cached DPI
    std::int32_t scale_percent;
    // Clamped to 400-2000
    std::uint32_t hdr_peak_nits;
  };

  struct rust_sunshine_host_t {
    void (*set_driver_status)(int status, int selection);
    // VDISPLAY::applyConfiguredRenderAdapterPreference
    bool (*apply_render_adapter)(const char *context);
    rust_sunshine_config_t (*get_config)();
    std::uint32_t (*get_scale_percent)(std::uint32_t width, std::uint32_t height);
    // The secured private state directory, false when unavailable
    bool (*get_private_directory)(void *context, rust_write_bytes_t write);
    // The refresh rates Windows lists for the device; false when it isn't enumerated
    bool (*get_refresh_rates)(const char *device_id, void *context, void (*write)(void *context, std::uint32_t numerator, std::uint32_t denominator));
    // A capture observation of the device's next fresh frame
    void *(*watch_capture)(const char *device_id);
    bool (*is_capture_observed)(void *observation);
    void (*release_capture)(void *observation);
    // Raises mail::switch_display
    void (*switch_display)();
  };

  struct rust_sunshine_request_t {
    const char *client_uid;
    const char *client_name;
    const char *hdr_profile;
    std::uint32_t width;
    std::uint32_t height;
    std::uint32_t fps;
    std::uint32_t refresh_millihz;
    std::uint32_t descriptor_millihz;
    const struct _GUID *guid;
    // -1 leaves HDR alone
    std::int8_t hdr_requested;
    bool replace_existing;
    bool preserve_peers;
    bool requested_resolution_only;
  };

  struct rust_frame_push_target_t {
    std::uint64_t lease_id;
    std::uint64_t display_id;
    std::uint64_t display_generation;
    std::uint32_t width;
    std::uint32_t height;
    std::uint32_t format;
    std::uint32_t color_space;
    std::uint32_t adapter_luid_low_part;
    std::int32_t adapter_luid_high_part;
    std::uint8_t owner_capability[32];
  };

  // probe_guid: the encoder-probe display's
  void rust_sunshine_init(rust_sunshine_host_t host, const struct _GUID *probe_guid);
  // VDISPLAY::DRIVER_STATUS; opens the control device without recovering the driver
  int rust_sunshine_open();
  void rust_sunshine_close();
  bool rust_sunshine_ensure_ready();
  // Never repairs a missing device node
  bool rust_sunshine_is_installed();
  // Keeps the control device open until released; null when closed
  const void *rust_sunshine_retain_transport();
  void rust_sunshine_release_transport(const void *transport);
  // Feeds the leases while there are any, feeding was asked for or within 30 s of starting; failed runs under the display mutation scope
  bool rust_sunshine_start_watchdog(rust_callback_t failed);
  void rust_sunshine_set_feeding(bool enable);
  bool rust_sunshine_set_render_adapter(const struct _LUID *luid, const wchar_t *name, std::uint64_t dedicated, std::uint64_t shared);
  bool rust_sunshine_render_adapter_matches(const struct _GUID *guid, const struct _LUID *luid, const char *context);
  bool rust_sunshine_create(const rust_sunshine_request_t *request, void *context, void (*write)(void *context, const rust_vdisplay_display_t *display));
  bool rust_sunshine_remove(const struct _GUID *guid);
  bool rust_sunshine_remove_all();
  void rust_sunshine_cancel_recovery(const struct _GUID *guid);
  void rust_sunshine_cancel_all_recovery();
  void rust_sunshine_shutdown_recovery();
  void rust_sunshine_join_recovery();
  bool rust_sunshine_supports_catalog();
  bool rust_sunshine_resolve_stable_device_id(const struct _GUID *guid, const char *stable_id, const char *preferred_output, const char *client_name, bool allow_any, void *context, rust_write_bytes_t write);
  bool rust_sunshine_supports_frame_push();
  // Writes the control device's path
  bool rust_sunshine_get_frame_push_target(const char *output, rust_frame_push_target_t *target, void *context, void (*write_path)(void *context, const wchar_t *path));
#endif
#ifdef __linux__
  struct rust_linux_display_host_t {
    // A display_target lease mutation, null when borrowers hold the outputs
    void *(*begin_mutation)();
    void (*end_mutation)(void *mutation);
    void (*set_mutation_unknown)(void *mutation);
    void (*fence_unknown_release)();
    // Writes each output platf::display_names_for_restore finds within the timeout
    void (*get_capture_outputs)(std::uint64_t timeout_ms, bool (*allowed)(), void *context, rust_write_bytes_t write);
    void (*get_display_names)(void *context, rust_write_bytes_t write);
    bool (*load_snapshot)(void *context, rust_write_bytes_t write);
    bool (*save_snapshot)(const char *snapshot);  ///< null clears it
    bool (*load_scale)(const char *identity, double *scale);
    void (*save_scale)(const char *identity, double scale);
    void (*clear_scales)();
    bool (*is_app_running)();
    bool (*has_capture_owner)();
    bool (*has_remote_monitor)();
    // Capture, a running app, a managed client identity, a Remote Monitor or a remote role
    bool (*has_recovery_owner)();
    bool (*try_lock_lifecycle)();
    void (*unlock_lifecycle)();
    void *(*reserve_cleanup)();
    void (*release_cleanup)(void *reservation);
    void (*complete_restored_cleanup)();
    void (*shutdown_topology)();
    bool (*is_gamescope_selected)();
  };

  struct rust_linux_display_capabilities_t {
    const char *backend_name;
    // Independent monitors, separate from capture HDR support
    bool independent_outputs;
    bool independent_outputs_ready;
    bool independent_outputs_hdr;
  };

  struct rust_linux_display_termination_t {
    bool topology_restored;
    bool virtual_displays_removed;
    bool physical_display_recovered;
  };

  // The display backend (Hyprland KMS, Gamescope, else private KScreen outputs) is selected from
  // the capture backend. Restores are queued to a worker: true means accepted.
  void rust_linux_display_init(rust_linux_display_host_t host);
  // Disables private outputs left enabled after a crash, or queues a saved topology's recovery
  bool rust_linux_display_initialize();
  bool rust_linux_display_revert();
  bool rust_linux_display_reset_persistence();
  void rust_linux_display_schedule_revert(std::uint64_t delay_ms, const char *reason);
  void rust_linux_display_cancel_revert();
  // drain: standalone shutdown waits for queued restoration
  void rust_linux_display_shutdown_restore(bool drain);
  // Restores when possible and disconnects every managed output, overriding owners
  rust_linux_display_termination_t rust_linux_display_terminate_all();
  rust_linux_display_capabilities_t rust_linux_display_get_capabilities();
  // display_device JSON; false if KScreen can't be queried
  bool rust_linux_display_enumerate(bool full, void *context, rust_write_bytes_t write);
  void rust_linux_display_get_capture_target(const char *requested, void *context, rust_write_bytes_t write);
  bool rust_linux_display_is_private_output(const char *output);
  // Backed by our VKMS driver
  bool rust_linux_display_is_kernel_output(const char *output);
  bool rust_linux_display_is_kernel_pool_available();
  std::size_t rust_linux_display_get_client_capacity();
  bool rust_linux_display_get_client_output(const char *client, void *context, rust_write_bytes_t write);
  // Remote Monitor: reserves or reclaims the client's connector
  bool rust_linux_display_remote_reserve(const char *client);
  // policy: 0 off (RTX HDR), 1 on (dummy plug HDR10), 2 keep the output's (dd_hdr_option disabled), 3 requested
  bool rust_linux_display_remote_resolve_hdr(const char *client, bool requested, std::uint8_t policy);
  // nodes: remote_display_topology::node_t as JSON
  bool rust_linux_display_remote_apply(const char *nodes);
  bool rust_linux_display_remote_get_capture_output(const char *client, int width, int height, int refresh_hz, bool hdr, void *context, rust_write_bytes_t write);
  // Releases the client's reservation only; topology apply does the disable
  bool rust_linux_display_remote_remove(const char *client);
  // An exact existing output: its mode and capture output, and a hold for rust_display_power_release
  void *rust_linux_display_observe_target(bool shared_virtual, const char *exact_id, rust_display_mode_t *mode, void *context, rust_write_bytes_t write);
  // Fences compositor and connector mutations for shutdown; safe from the signal wait path
  void rust_linux_display_preserve_for_shutdown();
  bool rust_linux_display_is_preserving_for_shutdown();
  void rust_display_power_release(void *hold);
#endif
  struct rust_input_t;

  struct rust_input_viewport_t {
    int offset_x;
    int offset_y;
    int width;
    int height;
    rust_str_t output_name;
  };

  struct rust_gamepad_state_t {
    std::uint32_t buttons;
    std::uint8_t left_trigger;
    std::uint8_t right_trigger;
    std::int16_t left_stick_x;
    std::int16_t left_stick_y;
    std::int16_t right_stick_x;
    std::int16_t right_stick_y;
  };

  // A touch, or a pen without pointer_id
  struct rust_input_contact_t {
    std::uint8_t event_type;
    std::uint8_t tool_type;
    std::uint8_t pen_buttons;
    std::uint8_t tilt;
    std::uint16_t rotation;
    std::uint32_t pointer_id;
    float x;
    float y;
    float pressure;
    float contact_area_major;
    float contact_area_minor;
  };

  struct rust_trackpad_t {
    std::uint8_t count;
    struct {
      std::uint32_t id;
      float x;
      float y;
    } contacts[5];
    float width;
    float height;
    std::uint32_t timestamp;
  };

  struct rust_steam_attributes_t {
    int id;
    std::uint8_t controller;
    std::uint8_t transport;
    std::uint8_t valid_mask;
    std::uint32_t firmware_build_time;
    std::uint32_t bootloader_build_time;
    std::uint32_t board_revision;
    std::uint32_t capabilities;
    std::uint32_t radio_firmware_build_time;
    std::uint32_t dongle_firmware_build_time;
    char build_id[16];
    char unit_serial[16];
    char board_serial[16];
  };

  // input::touch_port_t
  struct rust_input_geometry_t {
    int offset_x;
    int offset_y;
    int width;
    int height;
    int env_width;
    int env_height;
    int env_logical_width;
    int env_logical_height;
    float client_offset_x;
    float client_offset_y;
    float scalar_inv;
    float scalar_tpcoords;
    std::uint64_t capture_generation;
    std::uint64_t geometry_sequence;
    bool valid;
    rust_str_t output_name;
  };

  // Called on the task pool thread, except run. context is the one given to rust_input_new.
  struct rust_input_platform_t {
    void (*run)(void (*task)(void *), void *task_context, std::int64_t delay_us);
    void (*move_mouse)(int delta_x, int delta_y);
    void (*move_mouse_to)(const rust_input_viewport_t *viewport, float x, float y);
    void (*press_mouse)(int button, bool release);
    void (*scroll)(int distance, bool horizontal);
    bool (*requires_scroll_ticks)();
    void (*press_key)(std::uint16_t key, bool release, std::uint8_t flags);
    bool (*repeats_key_natively)(std::uint16_t key);
    void (*type_text)(const std::uint8_t *text, std::size_t length);
    void (*switch_display)(int index);
    void (*toggle_cursor)();
    bool (*create_gamepad)(void *context, int id, std::uint8_t controller, std::uint8_t type, std::uint16_t capabilities, std::uint32_t supported_buttons, bool persist, std::uint64_t speaker_owner);
    void (*update_gamepad)(int id, const rust_gamepad_state_t *state);
    void (*remove_gamepad)(int id);
    void (*touch_gamepad)(int id, std::uint8_t controller, std::uint8_t event_type, std::uint32_t pointer_id, float x, float y, float pressure, std::uint8_t touchpad);
    void (*move_gamepad)(int id, std::uint8_t controller, std::uint8_t motion_type, float x, float y, float z);
    void (*report_gamepad_battery)(int id, std::uint8_t controller, std::uint8_t state, std::uint8_t percentage);
    void (*set_gamepad_attributes)(const rust_steam_attributes_t *attributes);
    void (*touch)(void *context, bool pen, const rust_input_viewport_t *viewport, const rust_input_contact_t *contact);
    void (*trackpad)(void *context, const rust_trackpad_t *trackpad);
    // The geometry published since generation, valid until the next call; null if none
    const rust_input_geometry_t *(*view_geometry)(void *context, std::uint64_t *generation);
    void (*free_context)(void *context);
  };

  void rust_input_init(const rust_input_platform_t *platform);
  // Takes context and frees it on the task pool thread once reset
  rust_input_t *rust_input_new(void *context, int guide_key, int guide_controller, bool persist_gamepads);
  // Called on the control thread with a decrypted input packet
  void rust_input_queue(const rust_input_t *input, const std::uint8_t *data, std::size_t length);
  // Stops taking packets and releases the session's keys, buttons, controllers and contacts
  void rust_input_reset(const rust_input_t *input);
  bool rust_input_has_gamepad(const rust_input_t *input);
  void rust_input_free(rust_input_t *input);
}

inline void rust_write_string(void *context, const std::uint8_t *data, std::size_t length) {
  static_cast<std::string *>(context)->assign(reinterpret_cast<const char *>(data), length);
}

#ifdef _WIN32
inline rust_cancel_t rust_cancel_of(const std::function<bool()> &cancelled) {
  return {&cancelled, cancelled ? +[](const void *context) {
    return (*static_cast<const std::function<bool()> *>(context))();
  } : nullptr};
}


struct rust_display_mutation_deleter_t {
  void operator()(void *scope) const {
    rust_display_mutation_leave(scope);
  }
};

using rust_display_mutation_t = std::unique_ptr<void, rust_display_mutation_deleter_t>;

inline rust_display_mutation_t rust_enter_display_mutation(bool wait = false, const std::function<bool()> &cancelled = {}) {
  return rust_display_mutation_t(rust_display_mutation_enter(wait, rust_cancel_of(cancelled)));
}
#endif

struct rust_service_deleter_t {
  void operator()(void *service) const {
    rust_stop_service(service);
  }
};

using rust_service_t = std::unique_ptr<void, rust_service_deleter_t>;

struct rust_stream_session_deleter_t {
  void operator()(rust_stream_session_t *session) const {
    rust_stream_session_free(session);
  }
};

struct rust_input_deleter_t {
  void operator()(rust_input_t *input) const {
    rust_input_free(input);
  }
};
