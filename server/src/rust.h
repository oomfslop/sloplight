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
#include <optional>
#include <ostream>
#include <string>
#include <string_view>
#include <vector>

#include "nvenc/nvenc_config.h"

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

  // Takes the query parameters of a GET as a JSON object, else the body (the nvhttp desk: {call, ...}),
  // and passes JSON. On failure it passes an error message and returns false.
  using rust_webui_query_t = bool (*)(rust_str_t input, void *context, rust_write_bytes_t write);

  // Called on the route threads
  struct rust_nvhttp_platform_t {
    bool (*is_tearing_down)();  ///< RTSP teardown runs, which a start yields the lifecycle gate to
    void (*terminate_sessions)(bool preserve_deferred_launch);
    // Ends the client's RTSP sessions, gracefully for a paired-client request; writes the
    // generations of the pending Remote Input launches it removed, 8 bytes each, unless write is null
    bool (*disconnect_sessions)(rust_str_t client, bool graceful, void *context, rust_write_bytes_t write);
    void (*notify_monitor_unpair)(rust_str_t client);
    bool (*has_running_video)(rust_str_t client);
    // Writes the hardware metrics sample as JSON, sampled at most every interval
    bool (*sample_metrics)(int interval_ms, void *context, rust_write_bytes_t write);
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
    bool (*get_launchable_icon)(rust_str_t key, void *context, rust_write_bytes_t write);
    rust_webui_query_t desk;  ///< the launcher and the keyboard language
    // {hevc_mode, av1_mode, pyrowave_mode, yuv444: [h264, hevc, av1]}, as clients are told
    void (*get_encoder_caps)(void *context, rust_write_bytes_t write);
    // The serverinfo fields of the host's identity, frame limiter and virtual displays
    void (*get_host_state)(void *context, rust_write_bytes_t write);
    void (*get_mac_address)(rust_str_t local, void *context, rust_write_bytes_t write);
    // The outbound physical link to the peer, 0 if unknown, wireless or virtual
    std::uint64_t (*get_link_bps)(rust_str_t local, rust_str_t remote);
  };

  // Before the servers start; cert_pem and key_pem are the server's identity
  void rust_nvhttp_init(const rust_nvhttp_platform_t *platform, const char *cert_pem, const char *key_pem);
  // The GameStream HTTP and HTTPS servers, null if either can't start; stopped by rust_stop_service
  void *rust_nvhttp_serve(const char *address, std::uint16_t http_port, std::uint16_t https_port);
  // Refuses new stream mutations and ends a start waiting behind a cancel
  void rust_nvhttp_stop_admission();
  // After the servers stopped: waits for the running stream mutation and hardware metrics sample
  void rust_nvhttp_join();
  // Runs the host end-stream shortcut's terminal action, excluding /cancel
  void rust_nvhttp_run_exclusive(void *context, void (*run)(void *context));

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

  struct rust_launch_monitor_state_t {
    bool accepted;
    bool ready;
    bool retryable;
    bool hdr_enabled;
  };

  // Called on the route worker with the stream lifecycle gate held. JSON objects of config
  // overrides map raw config keys to values.
  struct rust_launch_platform_t {
    // The stream's side of an app launch: the frame limiter's warmup, and on Linux the launch environment.
    // Takes {app: {steam_id, cmd, working_dir, frame_generation_enabled, frame_generation_provider,
    // lossless_scaling_framegen}, env: [[name, value]], lossless_warmup} and writes {status, cmd, working_dir,
    // env: [[name, value]], stream_keys}
    void (*prepare_app_launch)(const rust_launch_session_t *session, rust_str_t request, void *context, rust_write_bytes_t write);
    // Writes {sunshine_name, output_name, virtual_display_mode, virtual_display_layout, configuration_option,
    // hdr_request_override, virtual_display_scale_percent, config_revert_on_disconnect, terminate_on_first_request,
    // confirm_app_replacement, refresh_multiplier, fixed_refresh_millihz, vrr_fixed_refresh_millihz, rtx_hdr,
    // windows_build?}
    void (*get_config)(void *context, rust_write_bytes_t write);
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
    int (*get_encryption_mode)(rust_str_t address);
    // address:port of the RTSP setup on the local address
    void (*get_rtsp_address)(rust_str_t local, void *context, rust_write_bytes_t write);
    // platf::display_names(), one write each
    void (*get_capture_outputs)(void *context, rust_write_bytes_t write);
    bool (*probe_encoders)();  ///< true if it failed
    bool (*has_successful_encoder_probe)();
    bool (*is_virtual_display_ready)();
    void (*refresh_monitor_baseline)(bool extend_active_stream);
#ifdef _WIN32
    struct {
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
      bool (*supports_resolution_catalog)();  ///< VDISPLAY::supportsRequestedResolutionCatalog
      void (*set_shared_guid)(rust_str_t guid);  ///< persisted
      bool (*does_render_adapter_match)(const std::uint8_t *guid, rust_str_t context);
      bool (*should_auto_enable_virtual_display)();
      void (*set_client_scale_percent)(int percent);
      void (*request_capture_reinit)();
    } windows;
#endif
  };

  void rust_launch_init(const rust_launch_platform_t *platform);
  // The Remote Input transport of the generation is gone
  void rust_launch_notify_input_lost(const char *client, std::uint64_t generation);

  bool rust_remote_has_owners();
  bool rust_remote_forget_owner(const char *client, std::uint8_t role, std::uint64_t generation);
  // Forgets the monitor owners whose display isn't accepted
  void rust_remote_reconcile_monitor_owners(bool (*accepted)(rust_str_t client, std::uint64_t generation));

  // The virtual displays paired clients own, one stable identity each shared by their normal game
  // and Remote Monitor, and the desktop composed of them and the physical monitors
  struct rust_topology_mode_t {
    int width;
    int height;
    int refresh_hz;
    bool hdr;
  };

  // The platform's display runtime; each is null where the platform lacks it
  struct rust_topology_platform_t {
    bool (*create_or_reclaim)(rust_str_t client, rust_str_t label, const rust_topology_mode_t *mode);
    // May downgrade the requested state, like HDR, once the output was reclaimed
    void (*resolve_mode)(rust_str_t client, rust_topology_mode_t *mode);
    bool (*apply_composed_topology)(rust_str_t nodes);  ///< a JSON array of nodes
    // The exact shared output's actual geometry, without changing it
    bool (*observe_shared_mode)(rust_str_t client, rust_topology_mode_t *mode);
    // The effective color state once the output is active in the composed topology
    bool (*finalize_mode)(rust_str_t client, rust_topology_mode_t *mode, bool allow_mutation);
    // Writes the exact target's capture output once it has the mode
    bool (*get_exact_output)(rust_str_t client, const rust_topology_mode_t *mode, void *context, rust_write_bytes_t write);
    bool (*remove_owned_display)(rust_str_t client);
    std::size_t (*get_capacity)();
    // Removes the caller's output even when the remaining topology can't apply
    bool (*terminate_owned_display)(rust_str_t client);
    void (*get_plaintext_warning)(void *context, rust_write_bytes_t write);
  };

  // display_target's leases of borrowed exact outputs
  struct rust_target_leases_t {
    void *(*enter_mutation)();  ///< null while a borrow or another thread's mutation holds the outputs
    void (*leave_mutation)(void *mutation);
    bool (*is_protected)();
  };

  void rust_topology_init(const rust_topology_platform_t *platform);
  void rust_topology_init_leases(rust_target_leases_t leases);
  // The physical baseline as a JSON array of nodes; an idle refresh is ignored while managed displays own it
  void rust_topology_set_baseline(const char *nodes, bool idle);
  // Managed clients, else the protected Remote Monitor clients, one write each
  void rust_topology_get_clients(bool managed, void *context, rust_write_bytes_t write);
  bool rust_topology_has_owner();
  bool rust_topology_has_monitor_owner();
  // Drained normal games awaiting a failed restore don't count
  bool rust_topology_has_live_owner();
  // A pending game release still referenced by capture
  bool rust_topology_is_capture_draining();
  bool rust_topology_is_cleanup_allowed();
  // A physical REVERT may keep a paused game's output, but not a Remote Monitor's or one capture references
  bool rust_topology_is_restore_allowed();
  // Drained normal games without a Remote Monitor, none while capture runs; one write each
  void rust_topology_get_recovery_clients(bool capture_runtime_owned, void *context, rust_write_bytes_t write);
  // A capture's reference to its game's output, null if the game no longer owns it. Release it
  // after joining the capture, under the stream lifecycle gate.
  struct rust_topology_capture_t;
  rust_topology_capture_t *rust_topology_retain_capture(const char *client, std::uint64_t token);
  void rust_topology_release_capture(rust_topology_capture_t *reference);
  void rust_topology_release_drained();
  void rust_topology_release_games();
  // Under the stream lifecycle gate
  void rust_topology_release_idle(bool app_running, bool capture_runtime_owned);
  // After a guarded physical restoration succeeded, under the stream lifecycle gate
  void rust_topology_complete_restored_cleanup();
  // Preserving hands every display untouched to a successor host
  void rust_topology_shutdown(bool preserve_owned_displays);
  bool rust_topology_is_shutdown_complete();
  // Remote Monitor: these write the output, then the error
  void rust_topology_activate(const char *client, const char *label, rust_topology_mode_t mode, std::uint64_t generation, rust_launch_monitor_state_t *state, void *context, rust_write_bytes_t write);
  void rust_topology_snapshot(const char *client, std::uint64_t generation, rust_launch_monitor_state_t *state, void *context, rust_write_bytes_t write);
  bool rust_topology_release_monitor(const char *client, std::uint64_t generation, const char *reason);
  void rust_topology_notify_transport_lost(const char *client, std::uint64_t generation);
  void rust_topology_unpair(const char *client);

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
    // Locks or unlocks the apps file for this thread, recursively
    void (*lock_file)(bool lock);
#ifdef __linux__
    // platf::linux_security::open_readonly_beneath, for kernels without openat2
    int (*open_beneath)(int root, rust_str_t relative, std::uint64_t device, std::uint32_t owner, bool private_root);
#endif
  };

  // Restores the credential file from its backup before startup inspects it
  bool rust_state_recover_credentials();
  bool rust_state_check_primary(const char *json);
  // Persists the configured snapshot exclusions and restore preference for the display helper
  void rust_state_save_display_settings();
  // Hardens a directory holding private key material, true without doing anything off Windows
  bool rust_state_secure_private_directory(const char *path);
#ifdef _WIN32
  // Restores ACL inheritance on the config files, then re-hardens their credential directories
  void rust_state_repair_permissions(const char *config_file);
#endif

  // 0 if the state is unavailable, 1 if loaded, 2 if a new profile got a new host identity.
  // shared_guid is the shared virtual display's on Windows, else empty.
  int rust_clients_load(bool credentials_created, void *unique_id, void *shared_guid, rust_write_bytes_t write);
  // Saves nothing under FRESH_STATE, as the rest of these.
  bool rust_clients_save_state();
  void rust_clients_mark_seen(const char *uuid);
  // Passes the clients as the web UI lists them
  void rust_clients_list(void *context, rust_write_bytes_t write);

  // The session history database
  struct rust_history_store_t;
  // Creates the database or migrates it to schema_version, null if it can't be used
  rust_history_store_t *rust_history_open(const char *path, int schema_version);
  void rust_history_close(rust_history_store_t *store);
  bool rust_history_exec(rust_history_store_t *store, const char *sql);
  // Applies a writer command {kind, ...}: 1 if applied; for delete 0 deleted, 1 not found, 2 failed
  int rust_history_apply(rust_history_store_t *store, const char *command);
  // Owner-only on the database, its WAL files and its session_history directory
  void rust_history_restrict_permissions(const char *path);

  // assets is SUNSHINE_ASSETS_DIR
  void rust_apps_init(const rust_apps_platform_t *platform, const char *assets);

  struct rust_web_file_t {
    rust_str_t path;
    rust_str_t data;
  };

  struct rust_webui_platform_t {
    const rust_web_file_t *files;  ///< the built web UI, sorted by path
    std::size_t file_count;
    bool (*remote_allowed)(rust_str_t address);
    void (*restart)();
    rust_str_t config_file;
    rust_str_t appdata;
    rust_str_t build[5];  ///< version, commit, prerelease, branch, release date
    // Applies the saved settings now if hot or nothing streams, else once the streams end.
    // Returns whether they were applied now.
    bool (*apply_config)(bool hot);
    void (*set_vulkan_hdr_layer)(bool enabled);  ///< null off Windows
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
    // Reads the physical monitors into the display layout unless managed displays own it
    void (*refresh_display_baseline)();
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
  // False if the credentials file can't be used.
  bool rust_webui_load_credentials();
  bool rust_webui_save_credentials(const char *username, const char *password);
  // Passes a session for a paired client relaying to the web UI, false without credentials
  bool rust_webui_get_relay_token(const char *client_uuid, const char *client_name, void *context, rust_write_bytes_t write);

  // The hooks returning a string return the message of an exception they caught, else null
  struct rust_config_platform_t {
    // Writes {appdata, assets, host_name, gamepads, default_gamepad, min_log_level, windows_11}
    const char *(*get_context)(void *context, rust_write_bytes_t write);
    // Once the settings are installed: the web UI origin ACL, Windows' hotkeys, Linux's RTX HDR
    const char *(*apply)();
    // After a hot apply: the host stats sampler if it changed, session history, the log level if it changed
    const char *(*reload)(bool stats_changed, bool log_level_changed);
    // A pending launch, an RTSP session, or a stream session running or tearing down
    bool (*has_stream_sessions)();
#ifdef _WIN32
    const char *(*notify_rtx_hdr)();
    // A virtual output while the lock screen is up and a physical display can be captured instead
    bool (*should_defer_output)(const char *output);
#endif
  };

  // Parses the command line and applies the config, writing the error if it couldn't. Returns -1 if
  // settings_size isn't the size of Rust's settings, 1 to print the help and exit, else 2 with
  // --shortcut and 4 with --shortcut-admin
  int rust_config_init(std::size_t settings_size, const rust_config_platform_t *platform, int argc, char **argv, void *error, rust_write_bytes_t write);
  // Logs the settings of the last apply again
  void rust_config_log_settings();
  // body is a JSON object; a patch merges into the file instead of replacing it
  const char *rust_config_save(const char *path, const char *body, bool patch);
  void rust_config_apply_now();
  // Applies a reload deferred while sessions streamed once none do
  void rust_config_apply_deferred();
  void rust_config_mark_deferred_reload();
  // Session start and resume hold it while they read the settings; an apply waits for it
  void rust_config_lock_read_gate();
  void rust_config_unlock_read_gate();
  // The app and client overrides of the settings
  void rust_config_clear_overrides();
  bool rust_config_has_override(const char *key);
  bool rust_config_is_override_enabled(const char *key);
  // Milliseconds, 0 for ENet's default
  std::uint32_t rust_config_get_control_peer_timeout();
  // Never freed
  const char *rust_config_intern(const char *text, std::size_t length);
  // The output override, else the configured output
  const char *rust_config_get_active_output();
  const char *rust_config_get_output_override();  ///< null without one
  void rust_config_set_output_override(const char *output);  ///< null clears it
#ifdef _WIN32
  // The lock-screen virtual output worker; main stops it, then joins it before the configuration,
  // display helper and mail teardown
  void rust_config_stop_output_worker();
  void rust_config_join_output_worker();
#endif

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

  struct rust_process_stop_t {
    std::size_t terminate_sent;
    std::size_t kill_sent;
    std::size_t skipped;
    bool complete;
  };
  // What the app's processes need
  struct rust_process_platform_t {
    // Captures the processes before the game, or its launcher, starts in its directories
    bool (*begin_tracking)(bool launcher, const rust_str_t *dirs, std::size_t count, bool adopt_existing);
    // 0 if associated, 2 if not because the processes were unavailable, else 1; writes the tracked PIDs, 4 bytes each
    int (*finish_tracking)(bool launcher, void *context, rust_write_bytes_t write);
    bool (*tracked_alive)(bool launcher);
    void (*clear_tracking)(bool launcher);
    // False if no game process is tracked
    bool (*stop_tracked)(std::uint64_t grace_ms, rust_process_stop_t *result);
    bool (*path_is_within)(rust_str_t path, rust_str_t directory);
    bool (*shows_windows)(rust_str_t directory);
    void (*start_focus)(rust_str_t kind, rust_str_t id, const rust_str_t *dirs, std::size_t count);
    void (*stop_focus)();
    bool (*shutdown_requested)();
    // Collects the C++ side's detached children that exited
    void (*reap_detached)();
    std::uint64_t (*get_start_ticket)();  ///< host_stream_control's epoch, taken when a start is requested
    // host_stream_control's admission of a start requested at the ticket, null when refused
    void *(*enter_start)(std::uint64_t ticket);
    void (*leave_start)(void *admission);
    void *(*enter_activity)();  ///< null while host end-stream cleanup runs
    void (*leave_activity)(void *activity);
    void (*lock_lifecycle)();
    bool (*try_lock_lifecycle)();
    void (*unlock_lifecycle)();
    void *(*enter_refresh)();  ///< the lifecycle and apps file gates, null when one is busy
    void (*leave_refresh)(void *gates);
    bool (*has_capture_owner)();
    bool (*has_shared_owner)();
    void *(*reserve_cleanup)();
    void (*release_cleanup)(void *reservation);
    void (*show_stopped)(rust_str_t name);
    // The app no longer owns the Linux frame limiter's Proton hook
    void (*stop_frame_limiter)();
    void (*remove_limiter_state)(rust_str_t steam_id);
    void (*set_application_active)(bool active);
    int (*get_session_count)();
    // Prepares the frame limiter for {frame_generation_enabled, gen1_framegen_fix, gen2_framegen_fix,
    // lossless_scaling_framegen, frame_generation_provider, virtual_screen, virtual_display_mode_override,
    // output_name_override}; true to wait for RTSS
    bool (*prepare_deferred_launch)(rust_str_t app, int rtss_limit);
  };
  void rust_process_init(const rust_process_platform_t *platform);
  // Starts checking whether a paused app still runs
  void rust_process_start();
  // Stops that and ends the app
  void rust_process_stop();
  // Reloads the apps file, now or once the stream lifecycle allows it
  void rust_process_refresh();
  // The running app's ID, 0 before any and -1 after one ended
  int rust_process_get_app_id();
  // The running app's ID, 0 if none, ending the session of an app that exited
  int rust_process_poll_app();
  // Ends the running app and its session, keeping its processes if asked
  void rust_process_terminate_app(bool keep_app_running);
  // An app-triggered display revert waiting for the final stream to end, once
  bool rust_process_consume_deferred_revert();
  // Whether an app runs; writes its client's UUID
  bool rust_process_get_active_game(std::uint64_t *vdd_token, void *context, rust_write_bytes_t write);
  // The app last launched
  void rust_process_get_app_name(void *context, rust_write_bytes_t write);
  // Applies the app's RTX HDR overrides (a JSON object) to the session running it
  bool rust_process_update_live_overrides(const char *uuid, const char *overrides);
#ifdef _WIN32
  // Whether an app runs; writes its name. trackable is whether its processes are known.
  bool rust_process_get_running_app(bool *trackable, void *context, rust_write_bytes_t write);
  bool rust_process_contains_pid(std::uint32_t pid);
#elif defined(__linux__)
  // Writes [provider, identity] of the running app, false while its state is busy
  bool rust_process_get_focus_identity(void *context, rust_write_bytes_t write);
#endif
  // An observed exact display target's mode
  struct rust_display_mode_t {
    int width;
    int height;
    std::uint32_t refresh_millihz;
    bool hdr;
  };

#ifdef _WIN32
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
    bool (*is_lock_screen_active)();
  };

  void rust_display_host_init(rust_display_host_t host);
  struct rust_display_request_host_t {
    // VDISPLAY::resolveActiveVirtualDisplayDeviceIdForStableId without the generic fallback
    bool (*resolve_stable_device_id)(const char *stable_id, const char *preferred_output, const char *client_name, void *context, rust_write_bytes_t write);
    // V-Sync is disabled without NVIDIA Control Panel frame limiting
    bool (*is_best_effort_refresh)();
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
  bool rust_vdisplay_is_protected(const struct _GUID *guid);
  bool rust_vdisplay_is_protected_name(const wchar_t *device_name);

  struct rust_sudovda_host_t {
    void (*set_driver_status)(int status, int selection);
    int (*get_driver_status)();
    // VDISPLAY::applyConfiguredRenderAdapterPreference
    bool (*apply_render_adapter)(const char *context);
    std::uint32_t (*get_scale_percent)(std::uint32_t width, std::uint32_t height);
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
  // nodes: the topology nodes as JSON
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

inline void rust_write_strings(void *context, const std::uint8_t *data, std::size_t length) {
  static_cast<std::vector<std::string> *>(context)->emplace_back(reinterpret_cast<const char *>(data), length);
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

// A string of the settings, interned by Rust and never freed
struct rust_config_str_t {
  const char *value;  ///< null before the config is applied

  const char *c_str() const {
    return value ? value : "";
  }

  const char *data() const {
    return c_str();
  }

  std::size_t size() const {
    return std::string_view(c_str()).size();
  }

  bool empty() const {
    return !*c_str();
  }

  operator std::string_view() const {
    return c_str();
  }

  operator std::string() const {
    return c_str();
  }

  rust_config_str_t &operator=(std::string_view text) {
    value = rust_config_intern(text.data(), text.size());
    return *this;
  }

  friend bool operator==(rust_config_str_t text, std::string_view other) {
    return std::string_view(text.c_str()) == other;
  }

  friend std::ostream &operator<<(std::ostream &stream, rust_config_str_t text) {
    return stream << text.c_str();
  }
};

template<class Json>
void to_json(Json &json, const rust_config_str_t &text) {
  json = text.c_str();
}

struct rust_config_int_t {
  bool has_value;
  int value;

  explicit operator bool() const {
    return has_value;
  }

  int operator*() const {
    return value;
  }

  int value_or(int fallback) const {
    return has_value ? value : fallback;
  }

  operator std::optional<int>() const {
    return has_value ? std::optional<int> {value} : std::nullopt;
  }
};

// The settings Rust applied, a field for each one of its mirror in settings.rs, in order
namespace config {
  constexpr int SUNSHINE_VIRTUAL_DISPLAY_MAX_PERMANENT_COUNT = 4;
  constexpr int ENCRYPTION_MODE_MANDATORY = 2;  // Always use video encryption and refuse clients that can't encrypt

  struct video_t {
    enum class virtual_display_mode_e {
      disabled,  ///< Use physical display (output_name)
      per_client,  ///< Create unique virtual display per client
      shared  ///< Use single shared virtual display for all clients
    };

    enum class virtual_display_layout_e {
      exclusive,  ///< Deactivate all other displays (only the virtual display stays visible)
      extended,  ///< Keep other displays active and extend the desktop with the virtual display
      extended_primary,  ///< Extend the desktop and force the virtual display to be primary
      extended_isolated,  ///< Extend the desktop and move the virtual display far away from other monitors
      extended_primary_isolated  ///< Extend the desktop, force the virtual display to be primary, and isolate it
    };

    int qp;  // higher == more compression and less quality
    int hevc_mode;
    int av1_mode;
    bool pyrowave;  ///< Advertise PyroWave (bitStreamFormat 3) when the capture GPU can encode it.
    int min_threads;  // Minimum number of threads/slices for CPU encoding

    struct {
      rust_config_str_t sw_preset;
      rust_config_str_t sw_tune;
      rust_config_int_t svtav1_preset;
    } sw;

    struct {
      int quality_preset;
      nvenc::nvenc_two_pass two_pass;
      int vbv_percentage_increase;
      bool adaptive_quantization;
      bool h264_cavlc;
      nvenc::split_encode_mode split_encode_mode;

      operator nvenc::nvenc_config() const {
        return {
          .quality_preset = quality_preset,
          .two_pass = two_pass,
          .vbv_percentage_increase = vbv_percentage_increase,
          .adaptive_quantization = adaptive_quantization,
          .h264_cavlc = h264_cavlc,
          .split_encode_mode = split_encode_mode,
        };
      }
    } nv;

    bool nv_realtime_hags;
    bool nv_opengl_vulkan_on_dxgi;
    bool nv_sunshine_high_power_mode;

    struct {
      int preset;
      int multipass;
      int h264_coder;
      int aq;
      int vbv_percentage_increase;
      int split_encode_mode;
    } nv_legacy;

    struct {
      rust_config_int_t qsv_preset;
      rust_config_int_t qsv_cavlc;
      bool qsv_slow_hevc;
    } qsv;

    struct {
      rust_config_int_t amd_usage_h264;
      rust_config_int_t amd_usage_hevc;
      rust_config_int_t amd_usage_av1;
      rust_config_int_t amd_rc_h264;
      rust_config_int_t amd_rc_hevc;
      rust_config_int_t amd_rc_av1;
      rust_config_int_t amd_qvbr_quality_level;
      rust_config_int_t amd_enforce_hrd;
      rust_config_int_t amd_quality_h264;  // nullopt = follow usage-preset default
      rust_config_int_t amd_quality_hevc;  // nullopt = follow usage-preset default
      rust_config_int_t amd_quality_av1;  // nullopt = follow usage-preset default
      rust_config_int_t amd_preanalysis;
      rust_config_int_t amd_vbaq;  // nullopt = follow usage-preset default
      int amd_coder;
      // Native AMF encoder (amdvce_experimental) tuning knobs.
      int amd_ltr_frames;  // Long-term reference frames for RFI (0 = off)
      int amd_input_queue_size;  // AMF input queue depth (0 = driver default)
      // Curated tri-state native-AMF feature knobs. nullopt (auto) leaves the
      // AMF driver default untouched; 1 forces the property on and 0 forces it
      // off, both explicit values are applied and read back like any other.
      rust_config_int_t amd_smart_access_video;  // Multi-VCN encode (Smart Access Video): 1=on, 0=off
      rust_config_int_t amd_lowlatency_mode;  // AMF LOWLATENCY_MODE (H.264/HEVC): 1=on, 0=off
      rust_config_int_t amd_high_motion_quality_boost;  // High-motion quality boost: 1=on, 0=off
      rust_config_int_t amd_av1_screen_content;  // AV1 screen-content tools: 1=on, 0=off
      rust_config_int_t amd_av1_latency_mode;  // AV1 encoding-latency mode (0-3)
      int amd_av1_tiles;  // Native AV1 tile override (0=auto; experimental 1/2/4)
    } amd;

    struct {
      int vt_allow_sw;
      int vt_require_sw;
      int vt_realtime;
    } vt;

    struct {
      bool strict_rc_buffer;
    } vaapi;

    struct {
      int tune;  // 0=default, 1=hq, 2=ll, 3=ull, 4=lossless
      int rc_mode;  // 0=driver, 1=cqp, 2=cbr, 4=vbr
    } vk;

    // NVIDIA TrueHDR (RTX HDR) SDR->HDR synthesis. Conversion is opt-in per app via
    // runtime overrides.
    // Tuning dials mirror the NVIDIA App RTX HDR overlay. Per-app overrides live in apps.json.
    struct {
      bool enabled;  ///< Enables conversion when an app/client runtime override opts the stream in.
      int sdr_brightness;  ///< 0..100 brightness boost for desktop/non-matching RTX HDR fallback frames
      int contrast;  ///< -100..100 (overlay "Contrast", default 0 = neutral)
      int saturation;  ///< -100..100 (overlay "Saturation", default 0 = neutral)
      int middle_gray;  ///< 10..100 (overlay "Middle Gray", default 50)
      int peak_brightness;  ///< 400..2000 nits (overlay "Peak Brightness", default 1000)
    } rtx_hdr;

    rust_config_str_t capture;
    rust_config_str_t encoder;
    rust_config_str_t adapter_name;
    rust_config_str_t adapter_pnp_id;
    rust_config_str_t output_name;

    virtual_display_mode_e virtual_display_mode;
    virtual_display_layout_e virtual_display_layout;

    int virtual_display_max_clients;  ///< Shared normal-game/Remote Monitor client identity limit (1..8).

    bool remote_monitor_mute_audio;  ///< Do not capture or transmit audio for Remote Monitor sessions.
    bool remote_monitor_disconnect_on_stream_end;  ///< Release a Remote Monitor when its RTSP stream ends.
    bool remote_monitor_disconnect_on_client_disconnect;  ///< Release a Remote Monitor when its paired client transport disconnects.
    bool remote_monitor_terminate_on_first_request;  ///< Let extra clients terminate the active game with one Terminate request.
    bool remote_monitor_confirm_app_replacement;  ///< Require confirmation before an ungated launch replaces the active game.

    struct dd_t {
      enum class config_option_e {
        disabled,  ///< Disable the configuration for the device.
        verify_only,
        ensure_active,
        ensure_primary,
        ensure_only_display
      };

      enum class refresh_rate_option_e {
        disabled,  ///< Do not change refresh rate.
        automatic,  ///< Change refresh rate and use the one received from Moonlight.
        manual,  ///< Change refresh rate and use the manually provided one.
        prefer_highest  ///< Prefer the highest available refresh rate for the selected resolution.
      };

      enum class hdr_option_e {
        disabled,  ///< Do not change HDR settings.
        automatic  ///< Change HDR settings and use the state requested by Moonlight.
      };

      enum class hdr_request_override_e {
        automatic,  ///< Use HDR state requested by the client.
        force_on,  ///< Force HDR enabled for the session.
        force_off  ///< Force HDR disabled for the session.
      };

      config_option_e configuration_option;
      refresh_rate_option_e refresh_rate_option;
      hdr_option_e hdr_option;
      hdr_request_override_e hdr_request_override;
      std::int64_t config_revert_delay;  ///< Milliseconds to wait until settings are reverted (after stream ends/app exists).
      bool remove_virtual_display_after_restore;  ///< Remove captured virtual displays after confirmed final restore (Windows only).
      bool config_revert_on_disconnect;  ///< Specify whether to revert display configuration on client disconnect.
      int paused_virtual_display_timeout_secs;  ///< Optional delay before virtual display cleanup while stream is paused (0 keeps alive).
      int snapshot_restore_hotkey;  ///< Virtual-key code for restore hotkey (0 disables).
      std::uint32_t snapshot_restore_hotkey_modifiers;  ///< Modifier flags for the restore hotkey.
      int end_stream_hotkey;  ///< Optional host end-all-streams virtual key (0 disables).
      std::uint32_t end_stream_hotkey_modifiers;  ///< Modifier flags; at least one required.
      bool use_sunshine_virtual_display_driver;  ///< Use the Vibeshine Display Driver instead of rollback drivers such as SudoVDA.
      bool activate_virtual_display;  ///< Auto-activate Sunshine virtual display when selected as the target output.
      int virtual_display_scale_percent;  ///< Virtual-display scale percent (-1 is automatic; 0 preserves the compositor's choice).
      int virtual_display_permanent_count;  ///< Number of always-present Sunshine virtual displays to request when explicitly configured.
      bool virtual_display_permanent_count_configured;  ///< False preserves installs that predate this setting.

      struct {
        bool dummy_plug_hdr10;  ///< Force 30 Hz and HDR for physical dummy plugs (requires VSYNC override).
      } wa;

      bool vulkan_hdr_layer;  ///< Register the Vulkan HDR implicit layer that exposes HDR surface formats on virtual displays. Disable to recover from Vulkan access violations in third-party apps.
      bool wayland_hdr_compatibility;  ///< Opt in to native KDE/Wayland HDR launch environment compatibility for resolved HDR streams.
    } dd;

    int max_bitrate;  // Maximum bitrate, sets ceiling in kbps for bitrate requested from client
    double minimum_fps_target;  ///< Lowest framerate that will be used when streaming. Range 0-1000, 0 = half of client's requested framerate.
    bool capture_immediate;  ///< Forward each new frame as soon as the capture backend delivers it instead of sampling on the client frame-rate grid (lower latency, less regular cadence). Frames arriving faster than the client interval are coalesced.
    bool wgc_pacing_smoothing;  ///< Smooth WGC delivered frame cadence under low-latency (Reflex) source caps by snapping the pacing-group re-anchor back onto the prior grid instead of the jittery arrival phase. Disable for byte-for-byte legacy pacing.
    bool wgc_direct_encoder_input;  ///< GPU encoders read the WGC helper's shared frame directly instead of a host-side snapshot copy made on the capture device.
  };

  struct audio_t {
    rust_config_str_t sink;
    rust_config_str_t virtual_sink;
    bool stream;
    bool install_steam_drivers;
    bool sink_capture_only;  ///< Capture the selected Windows audio sink without changing default outputs.
    rust_config_str_t format;  ///< Encoded stream format: Opus, AC-3, or E-AC-3.
    bool high_quality_audio;  ///< Higher bitrate for negotiated Dolby streams; ignored for Opus.
  };

  struct stream_t {
    std::int64_t ping_timeout;  ///< milliseconds
    int fec_percentage;
    int video_max_batch_size_kb;
    bool pacing_batch_demand_limit;  ///< Experimental demand-based ordinary-video pacing quantum and batch sizing (default off).
    bool host_adaptive_pacing;  ///< Experimental loss-responsive packet spacing for ordinary video, never changing encoder bitrate or FPS (default off).
    int pyrowave_critical_fec_percentage;  ///< Parity on the PyroWave shards holding the coarsest wavelet level (at least 2 shards); 0 = none.

    // Video encryption settings for LAN and WAN streams
    int lan_encryption_mode;
    int wan_encryption_mode;
  };

  struct nvhttp_t {
    // Could be any of the following values:
    // pc|lan|wan
    rust_config_str_t origin_web_ui_allowed;

    rust_config_str_t pkey;
    rust_config_str_t cert;

    rust_config_str_t sunshine_name;

    rust_config_str_t file_state;
    rust_config_str_t vibeshine_file_state;

    rust_config_str_t external_ip;
  };

  struct input_t {
    rust_config_str_t gamepad;
    bool ds4_back_as_touchpad_click;
    bool motion_as_ds4;
    bool touchpad_as_ds4;
    // When forcing DS5 emulation via Inputtino, randomize the virtual controller MAC
    // to avoid client-side config mixing when controllers are swapped.
    bool ds5_inputtino_randomize_mac;
    // Apply native Sony audio endpoint compatibility to streamed Proton launches.
    bool proton_dualsense_compatibility;
    // Strength lift for streamed native actuator waveforms; 1.0 is unchanged.
    double dualsense_haptics_gain;

    rust_config_str_t keyboard_mouse_backend;

    bool always_send_scancodes;

    bool native_pen_touch;
  };

  struct frame_limiter_t {
    enum class virtual_display_capture_mode_e {
      enabled,
      disabled,
      legacy,
      vrr,  ///< Fixed 1000 Hz virtual display.
    };

    bool enable;

    // Provider selector. Linux defaults to Proton with a MangoHUD overlay;
    // Windows defaults to RTSS or NVIDIA Control Panel.
    // Supported values: "auto", "mangohud", "proton", "mangohud-proton",
    // "nvidia-control-panel", "rtss", "none".
    rust_config_str_t provider;

    // Optional FPS limit override in millihertz. 0 uses the stream's requested FPS.
    std::uint32_t fps_limit_millihz;

    // Linux MangoHUD overlay presentation. "custom" preserves the user's
    // configuration; 1-4 select MangoHUD's standard built-in presets.
    rust_config_str_t mangohud_preset;
    bool mangohud_always_show_graph;
    // MangoHUD's own limiter timing. Early favors smooth pacing; late favors latency.
    rust_config_str_t mangohud_limiter_method;

    // When enabled, Sunshine forces the NVIDIA driver VSYNC setting to Off during streams when available.
    // When NVIDIA overrides are unavailable, the display helper falls back to the highest refresh rate instead.
    // Restores the previous VSYNC state when streaming stops.
    bool disable_vsync;

    // Virtual-display capture policy. Enabled keeps the virtual display at a fixed 4x
    // refresh and lets WGC admit 2x desktop / 4x game frames without changing the mode.
    // VRR holds the virtual display at a fixed 1000 Hz regardless of stream FPS, with the
    // same WGC admission: DWM composes and WGC timestamps frames on the display's refresh
    // grid, so 1000 Hz keeps every frame within 1 ms of when the game presented it for
    // clients that pace playback from RTP timestamps.
    // Legacy uses a fixed 2x refresh; disabled leaves the automatic policy off.
    virtual_display_capture_mode_e virtual_display_capture_mode;

    [[nodiscard]] bool virtual_display_limiter_enabled() const {
      return virtual_display_capture_mode != virtual_display_capture_mode_e::disabled;
    }

    [[nodiscard]] bool game_aware_virtual_display_refresh_enabled() const {
      return virtual_display_capture_mode == virtual_display_capture_mode_e::enabled ||
             virtual_display_capture_mode == virtual_display_capture_mode_e::vrr;
    }

    [[nodiscard]] int fixed_virtual_display_refresh_multiplier() const {
      if (virtual_display_capture_mode == virtual_display_capture_mode_e::legacy) {
        return 2;
      }
      return virtual_display_capture_mode == virtual_display_capture_mode_e::enabled ? 4 : 1;
    }

    // Exact virtual-display refresh that replaces the multiplier; 0 when unused. VRR mode
    // always uses it; Automatic uses it when the client requested VRR presentation
    // (clientVrrRequested), because such clients pace playback from the RTP timestamps.
    [[nodiscard]] std::uint32_t fixed_virtual_display_refresh_millihz(const bool client_vrr_requested = false) const {
      const bool vrr = virtual_display_capture_mode == virtual_display_capture_mode_e::vrr ||
                       (client_vrr_requested && virtual_display_capture_mode == virtual_display_capture_mode_e::enabled);
      return vrr ? 1'000'000u : 0u;
    }
  };

  // Windows-only: RTSS integration settings
  struct rtss_t {
    // SyncLimiter mode. One of: "async", "front edge sync", "back edge sync", "nvidia reflex".
    // If empty or unrecognized, SyncLimiter is not modified.
    rust_config_str_t frame_limit_type;

    // When enabled, the configured SyncLimiter mode may replace the automatic NVIDIA Reflex
    // policy for virtual-display streams. Game-provided frame generation still selects Reflex
    // unless the app/client supplies an explicit RTSS mode override.
    bool allow_virtual_display_override;
  };

  namespace flag {
    enum flag_e : std::size_t {
      PIN_STDIN = 0,  ///< Read PIN from stdin instead of http
      FRESH_STATE,  ///< Do not load or save state
      FORCE_VIDEO_HEADER_REPLACE,  ///< force replacing headers inside video data
      UPNP,  ///< Try Universal Plug 'n Play
      CONST_PIN,  ///< Use "universal" pin
    };
  }  // namespace flag

  struct sunshine_t {
    int min_log_level;
    std::uint32_t flags;  ///< 1 << flag::flag_e
    rust_config_str_t config_file;

    struct {
      rust_config_str_t name;
      int argc;
      char **argv;
    } cmd;

    std::uint16_t port;
    rust_config_str_t address_family;
    rust_config_str_t bind_address;

    rust_config_str_t log_file;
    bool system_tray;
    bool session_history_enabled;  ///< Persist stream/session history to SQLite
    int session_history_ttl_days;  ///< Delete ended sessions older than this many days (0 disables age pruning)
    int session_history_db_size_limit_mb;  ///< Approximate live DB quota in MiB (0 disables size pruning)
    bool realtime_stats_enabled;  ///< Sample live host stats (CPU/GPU/RAM/VRAM) for the web UI
    int realtime_stats_poll_interval_ms;  ///< Host stats sampler interval in milliseconds
  };

  struct app_focus_t {
    int attempts;
    int timeout_secs;
    bool exit_on_first;
  };

  struct settings_t {
    video_t video;
    audio_t audio;
    stream_t stream;
    nvhttp_t nvhttp;
    input_t input;
    frame_limiter_t frame_limiter;
    rtss_t rtss;
    sunshine_t sunshine;
    app_focus_t app_focus;
  };
}  // namespace config

extern "C" config::settings_t rust_settings;

namespace config {
  inline video_t &video = rust_settings.video;
  inline audio_t &audio = rust_settings.audio;
  inline stream_t &stream = rust_settings.stream;
  inline nvhttp_t &nvhttp = rust_settings.nvhttp;
  inline input_t &input = rust_settings.input;
  inline frame_limiter_t &frame_limiter = rust_settings.frame_limiter;
  inline rtss_t &rtss = rust_settings.rtss;
  inline sunshine_t &sunshine = rust_settings.sunshine;
  inline app_focus_t &app_focus = rust_settings.app_focus;

  inline rust_config_str_t get_active_output_name() {
    return {rust_config_get_active_output()};
  }
}  // namespace config
