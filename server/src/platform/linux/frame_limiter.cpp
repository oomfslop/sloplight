#include "frame_limiter.h"

#include "mangohud_policy.h"
#include "misc.h"
#include "smooth_motion_policy.h"
#include "wayland_hdr_compatibility.h"
#include "src/logging.h"
#include "src/rtsp.h"
#include "src/rust_games.h"
#include "src/boost_process_shim.h"
#ifdef SUNSHINE_BUILD_GAMESCOPE
  #include "gamescopegrab.h"
#endif

#include <boost/algorithm/string/predicate.hpp>
#include <nlohmann/json.hpp>

#include <algorithm>
#include <array>
#include <cerrno>
#include <charconv>
#include <chrono>
#include <cstdlib>
#include <filesystem>
#include <fstream>
#include <gio/gio.h>
#include <gio/gunixinputstream.h>
#include <memory>
#include <mutex>
#include <optional>
#include <poll.h>
#include <string>
#include <unistd.h>

namespace platf {
  namespace {
    struct limiter_lease {
      GSubprocess *process = nullptr;

      ~limiter_lease() {
        if (process) {
          // Disconnecting the client makes the generation-bound broker cancel
          // its exact transient unit. The socket policy dies with that unit.
          g_subprocess_force_exit(process);
          g_subprocess_wait(process, nullptr, nullptr);
          g_object_unref(process);
        }
      }

      bool alive() const {
        auto *output = g_subprocess_get_stdout_pipe(process);
        pollfd watched {g_unix_input_stream_get_fd(G_UNIX_INPUT_STREAM(output)), POLLIN, 0};
        const int result = poll(&watched, 1, 0);
        return result == 0 || (result < 0 && errno == EINTR);
      }
    };

    struct owner_policy_t {
      framegen::stream_start_policy_t stream;
      proton_launch_environment_t environment;
    };

    std::mutex limiter_mutex;
    std::array<std::optional<owner_policy_t>,
               static_cast<std::size_t>(frame_limiter_owner::application) + 1> owners {};
    std::unique_ptr<limiter_lease> lease;
    std::string active_signature;

    const char *color_mode_name(proton_color_mode color_mode) {
      switch (color_mode) {
        case proton_color_mode::hdr:
          return "hdr";
        case proton_color_mode::sdr10:
          return "sdr10";
        default:
          return "sdr";
      }
    }

    std::unique_ptr<limiter_lease> start(
      const mangohud::launch_policy_t &policy,
      const proton_launch_environment_t environment
    ) {
      const bool proton = mangohud::proton_provider_selected(config::frame_limiter.provider);
      gchar *mangohud_path = g_find_program_in_path("mangohud");
      const bool available = mangohud_path != nullptr;
      g_free(mangohud_path);
      const bool limiter_available = policy.enabled && (proton || available);
      const bool overlay = limiter_available && available &&
                           (!proton || mangohud::proton_overlay_provider_selected(config::frame_limiter.provider));
      const char *provider = !limiter_available ? "disabled" :
                             proton ? (overlay ? "mangohud-proton" : "proton") : "mangohud";
      const std::string limit = std::to_string(limiter_available ? policy.limit_millihz : 0);
      const auto &configured_preset = config::frame_limiter.mangohud_preset;
      const char *preset = overlay && (configured_preset == "1" || configured_preset == "2" ||
                                       configured_preset == "3" || configured_preset == "4") ?
                             configured_preset.c_str() :
                             "custom";
      const char *graph = overlay && config::frame_limiter.mangohud_always_show_graph ? "1" : "0";
      const char *method = limiter_available && !proton &&
                             config::frame_limiter.mangohud_limiter_method == "early" ?
                             "early" : "late";
      auto result = std::make_unique<limiter_lease>();
      GError *error = nullptr;
      if (std::getenv("VIBESHINE_MACHINE_HOST")) {
        result->process = g_subprocess_new(G_SUBPROCESS_FLAGS_STDOUT_PIPE, &error, "/usr/libexec/vibeshine/vibeshine-session-exec", "global-limiter", provider, limit.c_str(), preset, graph, method, color_mode_name(environment.color_mode), environment.wayland_hdr_compatibility ? "1" : "0", config::input.proton_dualsense_compatibility ? "1" : "0", nullptr);
      } else {
        result->process = g_subprocess_new(G_SUBPROCESS_FLAGS_STDOUT_PIPE, &error, "/usr/libexec/vibeshine/vibeshine-steam-launch", "--global", provider, limit.c_str(), preset, graph, method, "0", "0", color_mode_name(environment.color_mode), environment.wayland_hdr_compatibility ? "1" : "0", config::input.proton_dualsense_compatibility ? "1" : "0", nullptr);
      }
      if (!result->process) {
        BOOST_LOG(warning) << "Global Linux limiter: " << (error ? error->message : "helper unavailable");
        g_clear_error(&error);
        return {};
      }
      auto *output = g_subprocess_get_stdout_pipe(result->process);
      pollfd watched {g_unix_input_stream_get_fd(G_UNIX_INPUT_STREAM(output)), POLLIN, 0};
      const auto deadline = std::chrono::steady_clock::now() + std::chrono::seconds(15);
      std::string ready_line;
      while (std::chrono::steady_clock::now() < deadline) {
        const int ready = poll(&watched, 1, 100);
        if (ready < 0 && errno == EINTR) {
          continue;
        }
        if (ready < 0 || (ready > 0 && !(watched.revents & POLLIN))) {
          break;
        }
        if (!ready) {
          continue;
        }
        char token;
        if (read(watched.fd, &token, 1) != 1) {
          break;
        }
        if (token == '\n') {
          if (ready_line.starts_with("READY ")) {
            BOOST_LOG(info) << "Global Linux Proton stream policy ready in " << color_mode_name(environment.color_mode)
                            << " mode" << (limiter_available ? " with " + std::string(provider) +
                                                               " limiting at " + policy.limit + " FPS" : "")
                            << " for external launches (" << ready_line.substr(6) << " installations).";
            if (environment.wayland_hdr_compatibility) {
              BOOST_LOG(info) << "Wayland HDR compatibility enabled for external Proton application launches.";
              BOOST_LOG(debug) << "Wayland HDR compatibility flags applied through the session-owned Proton hook.";
            }
            return result;
          }
          break;
        }
        if (ready_line.size() >= 64) {
          break;
        }
        ready_line += token;
      }
      BOOST_LOG(warning) << "Global Linux Proton stream policy could not prepare external launches; managed launches remain available.";
      return {};
    }

    proton_launch_environment_t aggregate_environment() {
      bool sdr10 = false;
      bool hdr = false;
      bool wayland_hdr_compatibility = false;
      for (const auto &owner : owners) {
        if (!owner) {
          continue;
        }
        if (owner->environment.color_mode == proton_color_mode::hdr) {
          hdr = true;
          wayland_hdr_compatibility |= owner->environment.wayland_hdr_compatibility;
          continue;
        }
        sdr10 |= owner->environment.color_mode == proton_color_mode::sdr10;
      }
      if (hdr) {
        return {.color_mode = proton_color_mode::hdr,
                .wayland_hdr_compatibility = wayland_hdr_compatibility};
      }
      return {.color_mode = sdr10 ? proton_color_mode::sdr10 : proton_color_mode::sdr,
              .wayland_hdr_compatibility = false};
    }

    void reconcile() {
      const auto selected = std::find_if(owners.begin(), owners.end(), [](const auto &owner) {
        return owner.has_value();
      });
      if (selected == owners.end()) {
        lease.reset();
        active_signature.clear();
        return;
      }

      const auto policy = mangohud::make_launch_policy(
        config::frame_limiter.provider,
        config::frame_limiter.enable,
        config::frame_limiter.virtual_display_limiter_enabled(),
        (*selected)->stream,
        config::frame_limiter.fps_limit_millihz
      );
      const auto environment = aggregate_environment();
      const std::string signature = std::string(color_mode_name(environment.color_mode)) + "|" +
                                    (environment.wayland_hdr_compatibility ? "1|" : "0|") +
                                    (config::input.proton_dualsense_compatibility ? "1|" : "0|") +
                                    (policy.enabled ? "1|" + std::to_string(policy.limit_millihz) : "0") + "|" +
                                    std::string(config::frame_limiter.provider) + "|" +
                                    std::string(config::frame_limiter.mangohud_preset) + "|" +
                                    (config::frame_limiter.mangohud_always_show_graph ? "1" : "0") + "|" +
                                    std::string(config::frame_limiter.mangohud_limiter_method);
      if (lease && lease->alive() && signature == active_signature) {
        return;
      }
      lease.reset();
      active_signature.clear();
      lease = start(policy, environment);
      if (lease) {
        active_signature = signature;
      }
    }
  }  // namespace

  void frame_limiter_streaming_start(
    frame_limiter_owner owner,
    const framegen::stream_start_policy_t &stream_policy,
    proton_launch_environment_t environment
  ) {
    std::lock_guard lock(limiter_mutex);
    owners[static_cast<std::size_t>(owner)] = owner_policy_t {stream_policy, environment};
    reconcile();
  }

  void frame_limiter_streaming_stop(frame_limiter_owner owner, bool) {
    std::lock_guard lock(limiter_mutex);
    owners[static_cast<std::size_t>(owner)].reset();
    reconcile();
  }

  namespace {
    bool nvidia_present_layer_installed() {
      static const bool installed = []() {
        constexpr std::array<std::string_view, 3> manifest_directories {
          "/etc/vulkan/implicit_layer.d",
          "/usr/local/share/vulkan/implicit_layer.d",
          "/usr/share/vulkan/implicit_layer.d",
        };
        for (const auto directory : manifest_directories) {
          std::error_code ec;
          for (const auto &entry : std::filesystem::directory_iterator(directory, ec)) {
            if (ec) {
              break;
            }
            if (!entry.is_regular_file(ec) || entry.path().extension() != ".json") {
              continue;
            }
            std::ifstream manifest(entry.path());
            std::string contents(
              (std::istreambuf_iterator<char>(manifest)),
              std::istreambuf_iterator<char>()
            );
            if (
              contents.find("VK_LAYER_NV_present") != std::string::npos &&
              contents.find("libnvidia-present") != std::string::npos
            ) {
              return true;
            }
          }
        }
        return false;
      }();
      return installed;
    }
  }  // namespace

  nlohmann::json prepare_app_environment(const rtsp_stream::launch_session_t &session, const nlohmann::json &app, const nlohmann::json &env) {
    std::map<std::string, std::string> values;
    for (const auto &pair : env) {
      values[pair.at(0).get<std::string>()] = pair.at(1).get<std::string>();
    }
    nlohmann::json result {
      {"status", 0},
      {"cmd", app.at("cmd")},
      {"working_dir", app.at("working_dir")},
      {"env", nlohmann::json::array()},
      {"stream_keys", nlohmann::json::array()},
    };
    const auto set = [&](const std::string &key, const std::string &value) {
      values[key] = value;
      result["env"].push_back({key, value});
    };
    const auto steam_id = app.at("steam_id").get<std::string>();
    const auto frame_generation_provider = app.at("frame_generation_provider").get<std::string>();
    const bool stream_hdr = rtsp_stream::effective_hdr_requested(session);
    const bool source_hdr = rtsp_stream::hdr_capture_required(session, config::video);
    const auto wayland_hdr_compatibility = platf::wayland_hdr_compatibility::resolve(
      config::video.dd.wayland_hdr_compatibility,
      platf::wayland_hdr_compatibility::selected_session_is_wayland(
        window_system == window_system_e::WAYLAND
      ),
      source_hdr
    );
    auto set_stream_environment_default = [&](const char *key, const char *value) {
      if (!values[key].empty()) {
        return false;
      }
      set(key, value);
      result["stream_keys"].push_back(key);
      return true;
    };
    if (config::input.proton_dualsense_compatibility) {
      (void) set_stream_environment_default("PROTON_KEEP_SONY_AUDIO_ENDPOINT_VISIBLE", "1");
      (void) set_stream_environment_default("PROTON_SONY_WINDOWS_DEVICE_NAMES", "1");
    }
    if (wayland_hdr_compatibility.enabled) {
      (void) set_stream_environment_default("ENABLE_HDR_WSI", "1");
      BOOST_LOG(info) << "Wayland HDR compatibility enabled for application launch.";
      BOOST_LOG(debug) << "Wayland HDR compatibility applied ENABLE_HDR_WSI to the launch environment.";
    } else if (config::video.dd.wayland_hdr_compatibility) {
      if (session.prefer_sdr_10bit) {
        BOOST_LOG(debug) << "Wayland HDR compatibility skipped: 10-bit SDR preferred.";
      } else if (session.force_sdr) {
        BOOST_LOG(debug) << "Wayland HDR compatibility skipped: HDR disabled by the final session/display policy.";
      } else if (wayland_hdr_compatibility.suppression_reason ==
                 platf::wayland_hdr_compatibility::suppression_reason_e::not_wayland) {
        BOOST_LOG(debug) << "Wayland HDR compatibility skipped: the active session is not Wayland.";
      } else {
        BOOST_LOG(debug) << "Wayland HDR compatibility skipped: session resolved to SDR.";
      }
    }

    const bool mangohud_uses_lossless_limit =
      app.at("lossless_scaling_framegen").get<bool>() &&
      boost::iequals(frame_generation_provider, "lossless-scaling");
    const auto mangohud_stream_policy = rtsp_stream::make_framegen_stream_start_policy(
      session,
      mangohud_uses_lossless_limit ? session.lossless_scaling_rtss_limit : std::nullopt,
      config::video.capture,
      false,
      config::frame_limiter.virtual_display_limiter_enabled(),
      config::frame_limiter.fixed_virtual_display_refresh_multiplier(),
      config::frame_limiter.fixed_virtual_display_refresh_millihz(session.client_vrr_requested)
    );
    const auto mangohud_policy = mangohud::make_launch_policy(
      config::frame_limiter.provider,
      config::frame_limiter.enable,
      config::frame_limiter.virtual_display_limiter_enabled(),
      mangohud_stream_policy,
      config::frame_limiter.fps_limit_millihz
    );
    const bool proton_limiter = mangohud::proton_provider_selected(config::frame_limiter.provider);
    const bool proton_overlay_requested =
      mangohud::proton_overlay_provider_selected(config::frame_limiter.provider);
    const bool mangohud_available = !boost_process_shim::search_path("mangohud").empty();
    const auto smooth_motion_policy = smooth_motion::make_launch_policy(
      app.at("frame_generation_enabled").get<bool>(),
      frame_generation_provider,
      mangohud_policy.enabled && !proton_limiter
    );
#ifdef SUNSHINE_BUILD_GAMESCOPE
    const bool gamescope_steam_launch = !steam_id.empty() && gamescope_capture_selected();
#else
    const bool gamescope_steam_launch = false;
#endif
    if (gamescope_steam_launch) {
      // Catalog commands may have been generated in Desktop Mode and contain
      // a direct Proton launch. Resolve ownership at launch time so Steam can
      // manage the game's window, focus and runtime in Gaming Mode.
      std::string command;
      rust_steam_launch_command(steam_id.c_str(), &command, rust_write_string);
      result["cmd"] = command;
      if (command.empty()) {
        BOOST_LOG(error) << "Invalid Steam app ID for Gaming Mode launch: [" << steam_id << "].";
        result["status"] = 400;
        return result;
      }
      BOOST_LOG(info) << "Gaming Mode: handing Steam app " << steam_id << " to the running Steam client.";
      if (smooth_motion_policy.enabled) {
        BOOST_LOG(warning) << "Smooth Motion cannot be injected through the running Gaming Mode Steam client.";
      }
    }
    bool inherited_steam_environment_ready = !gamescope_steam_launch;
    bool session_steam_direct_launch = false;
    bool steam_proton_launch = false;
    const bool effective_frame_limiter =
      mangohud_policy.enabled && (proton_limiter || mangohud_available);
    const bool direct_steam_launch_required =
      !gamescope_steam_launch &&
      !steam_id.empty() &&
      // An already-running Steam broker cannot inherit environment changes from
      // a later `steam -applaunch` process. Features whose behavior is carried by
      // environment variables must therefore resolve a direct game command.
      (config::input.proton_dualsense_compatibility || effective_frame_limiter || smooth_motion_policy.enabled || stream_hdr);
    if (direct_steam_launch_required) {
      inherited_steam_environment_ready = false;
      std::uint32_t steam_app_id = 0;
      const auto *steam_id_begin = steam_id.data();
      const auto *steam_id_end = steam_id_begin + steam_id.size();
      const auto parsed_steam_id = std::from_chars(steam_id_begin, steam_id_end, steam_app_id);
      if (parsed_steam_id.ec == std::errc {} && parsed_steam_id.ptr == steam_id_end && steam_app_id != 0) {
        std::string discovered;
        rust_steam_discover(&discovered, rust_write_string);
        const auto games = nlohmann::json::parse(discovered).at("games");
        const auto game = std::find_if(games.begin(), games.end(), [steam_app_id](const auto &candidate) {
          return candidate.at("app_id") == steam_app_id && candidate.at("installed") == true;
        });
        if (game != games.end()) {
          steam_proton_launch = game->at("launch_os") == "windows";
          if (std::getenv("VIBESHINE_MACHINE_HOST")) {
            const bool proton_overlay_enabled =
              effective_frame_limiter && proton_limiter &&
              proton_overlay_requested && mangohud_available;
            const bool mangohud_limiter_enabled =
              effective_frame_limiter && !proton_limiter;
            const std::string provider = proton_overlay_enabled ? "mangohud-proton" :
                                                                  (effective_frame_limiter && proton_limiter ? "proton" :
                                                                                                               (mangohud_limiter_enabled ? "mangohud" : "disabled"));
            const bool overlay = provider == "mangohud" || provider == "mangohud-proton";
            const std::string preset = config::frame_limiter.mangohud_preset;
            const nlohmann::json policy {
              {"provider", provider},
              {"limit_millihz", effective_frame_limiter ? mangohud_policy.limit_millihz : 0},
              {"preset", overlay && (preset == "1" || preset == "2" || preset == "3" || preset == "4") ? preset : "custom"},
              {"always_show_graph", overlay && config::frame_limiter.mangohud_always_show_graph},
              {"limiter_method", mangohud_limiter_enabled && config::frame_limiter.mangohud_limiter_method == "early" ? "early" : "late"},
              {"smooth_motion", smooth_motion_policy.enabled},
              {"smooth_motion_graphics_queue", smooth_motion_policy.enabled && smooth_motion_policy.use_graphics_queue},
              {"hdr", source_hdr},
              // The machine-side Steam catalog intentionally omits desktop
              // Proton metadata. The session helper re-discovers the app and
              // applies this policy only when its launch is actually Proton;
              // carrying the resolved Wayland/HDR bit here is therefore
              // required for the brokered direct launch to receive it.
              {"wayland_hdr_compatibility", wayland_hdr_compatibility.enabled},
              {"proton_dualsense_compatibility", config::input.proton_dualsense_compatibility},
              {"playstation_controller_attached", session.playstation_gamepad_mask != 0},
            };
            std::string command;
            rust_steam_session_launch_command(steam_app_id, policy.dump().c_str(), &command, rust_write_string);
            if (!command.empty()) {
              result["cmd"] = command;
              inherited_steam_environment_ready = true;
              session_steam_direct_launch = true;
              BOOST_LOG(info)
                << "Delegated direct Steam launch for app " << steam_app_id
                << " to the selected desktop session; no user path or launch option entered the machine host.";
            }
          } else {
            const auto direct_command = game->at("command").get<std::string>();
            if (!direct_command.empty() && direct_command != game->at("broker_command").get<std::string>()) {
              result["cmd"] = direct_command;
              if (const auto working_dir = game->at("working_dir").get<std::string>(); !working_dir.empty()) {
                result["working_dir"] = working_dir;
              }
              inherited_steam_environment_ready = true;
              BOOST_LOG(info)
                << "Resolved direct Steam launch for app " << steam_app_id
                << "; stream-owned environment and inherited Steam Launch Options will be applied to the game process.";
            }
          }
          if (!inherited_steam_environment_ready) {
            BOOST_LOG(error)
              << "Stream-owned launch features cannot activate for Steam app " << steam_app_id
              << " because a safe direct-launch request could not be constructed; the already-running Steam broker cannot inherit their environment.";
          }
        } else {
          const auto known = std::find_if(games.begin(), games.end(), [steam_app_id](const auto &candidate) {
            return candidate.at("app_id") == steam_app_id;
          });
          const std::string reason = games.empty() ?
            "the Steam catalog scan returned no games" :
            known == games.end() ?
              "the app is absent from the " + std::to_string(games.size()) + " scanned games" :
              "the app is present but not marked installed";
          BOOST_LOG(error)
            << "Stream-owned launch features cannot activate for Steam app " << steam_app_id
            << " because the installed game could not be resolved from Steam metadata: " << reason << '.';
          if (const char *machine_host = std::getenv("VIBESHINE_MACHINE_HOST"); machine_host && *machine_host) {
            // The raw apps.json command cannot run inside the machine host: it
            // has no desktop, and the broker refuses unauthorized commands.
            // Ask the Steam client in the desktop session to launch it instead.
            std::string command;
            rust_steam_launch_command(std::to_string(steam_app_id).c_str(), &command, rust_write_string);
            result["cmd"] = command;
            BOOST_LOG(warning)
              << "Falling back to a Steam client launch in the desktop session for app " << steam_app_id << '.';
          }
        }
      } else {
        BOOST_LOG(error)
          << "Stream-owned launch features cannot activate because the managed Steam app ID is invalid: ["
          << steam_id << "].";
      }
    }
    if (steam_proton_launch) {
      // Steam metadata is the reliable Proton discriminator. Native Steam and
      // arbitrary direct executables do not receive these Proton HDR flags.
      (void) set_stream_environment_default("PROTON_ENABLE_HDR", source_hdr ? "1" : "0");
      (void) set_stream_environment_default("DXVK_HDR", source_hdr ? "1" : "0");
      if (wayland_hdr_compatibility.enabled) {
        (void) set_stream_environment_default("PROTON_ENABLE_WAYLAND", "1");
        BOOST_LOG(debug) << "Wayland HDR compatibility applied Proton/DXVK launch flags.";
      }
    }
    const bool smooth_motion_launch_ready = smooth_motion_policy.enabled && inherited_steam_environment_ready;
    const bool mangohud_launch_ready = mangohud_policy.enabled && inherited_steam_environment_ready;
    set("NVPRESENT_ENABLE_SMOOTH_MOTION", smooth_motion_launch_ready ? "1" : "");
    set("NVPRESENT_QUEUE_FAMILY", smooth_motion_launch_ready && smooth_motion_policy.use_graphics_queue ? "1" : "");
    if (smooth_motion_launch_ready) {
      BOOST_LOG(info) << "NVIDIA Smooth Motion enabled for the application launch.";
      if (!nvidia_present_layer_installed()) {
        BOOST_LOG(error)
          << "NVIDIA Smooth Motion was selected, but the VK_LAYER_NV_present implicit Vulkan layer "
             "was not found. Install a current NVIDIA Linux driver before launching this app.";
      }
    }
    const auto existing_preload = values["LD_PRELOAD"];
    const auto write_state = [&](std::string_view provider, bool always_show_graph) {
      const auto &preset = config::frame_limiter.mangohud_preset;
      const rust_mangohud_limit_t limit {
        .provider = {provider.data(), provider.size()},
        .limit = {mangohud_policy.limit.data(), mangohud_policy.limit.size()},
        .preset = {preset.data(), preset.size()},
        .always_show_graph = always_show_graph,
        .early = config::frame_limiter.mangohud_limiter_method == "early",
      };
      return rust_mangohud_write_state({steam_id.data(), steam_id.size()}, &limit, false);
    };
    const auto disable_mangohud = [&] {
      set("MANGOHUD", "");
      set("MANGOHUD_CONFIG", "");
      set("MANGOHUD_FPS_LIMIT", "");
      set("LD_PRELOAD", mangohud::without_preload(existing_preload));
    };
    if (mangohud_policy.enabled && !mangohud_launch_ready) {
      disable_mangohud();
      BOOST_LOG(error)
        << "Linux frame limiter disabled for this launch because the game process cannot inherit its environment.";
    } else if (mangohud_policy.enabled && proton_limiter) {
      const bool proton_overlay_enabled = proton_overlay_requested && mangohud_available;
      if (proton_overlay_enabled) {
        set("MANGOHUD", "1");
        set("MANGOHUD_CONFIG", mangohud::overlay_config_override(
          {},
          config::frame_limiter.mangohud_preset,
          config::frame_limiter.mangohud_always_show_graph
        ));
        set("MANGOHUD_FPS_LIMIT", "");
        set("LD_PRELOAD", mangohud::with_preload(existing_preload));
      } else {
        disable_mangohud();
        if (proton_overlay_requested) {
          BOOST_LOG(warning)
            << "MangoHUD + Proton was requested, but mangohud was not found in PATH; "
               "continuing with the Proton renderer limiter only.";
        }
      }
      if (!steam_id.empty()) {
        if (session_steam_direct_launch) {
          BOOST_LOG(info) << "Proton DXVK/VKD3D frame limiter delegated at "
                          << mangohud_policy.limit << " FPS for Steam app "
                          << steam_id
                          << (proton_overlay_enabled ? " with the MangoHUD overlay." : ".");
        } else {
          if (!write_state(
                proton_overlay_enabled ? "mangohud-proton" : "proton",
                proton_overlay_enabled && config::frame_limiter.mangohud_always_show_graph
              )) {
            BOOST_LOG(warning) << "Could not write the Steam Proton limiter handoff state for app "
                               << steam_id << ".";
          } else {
            BOOST_LOG(info) << "Proton DXVK/VKD3D frame limiter ready at " << mangohud_policy.limit
                            << " FPS for Steam app " << steam_id
                            << (proton_overlay_enabled ? " with the MangoHUD overlay." : ".");
          }
        }
      } else {
        BOOST_LOG(warning)
          << "The Proton DXVK/VKD3D frame limiter requires a managed Steam Proton application.";
      }
    } else if (mangohud_policy.enabled) {
      if (!mangohud_available) {
        disable_mangohud();
        BOOST_LOG(warning) << "MangoHUD frame limiting requested, but mangohud was not found in PATH.";
      } else {
        // MANGOHUD enables the implicit Vulkan layer; the shim preload covers
        // native OpenGL. MANGOHUD_CONFIG survives Steam's container boundary;
        // MANGOHUD_FPS_LIMIT is also set for direct and newer-runtime launches.
        set("MANGOHUD", "1");
        set("MANGOHUD_CONFIG", mangohud::config_override(
          mangohud_policy.limit,
          config::frame_limiter.mangohud_preset,
          config::frame_limiter.mangohud_always_show_graph,
          config::frame_limiter.mangohud_limiter_method
        ));
        set("MANGOHUD_FPS_LIMIT", mangohud::fps_limit_environment_override(
          mangohud_policy.limit_millihz,
          mangohud_policy.limit
        ));
        set("LD_PRELOAD", mangohud::with_preload(existing_preload));
        BOOST_LOG(info) << "MangoHUD frame limiter enabled at " << mangohud_policy.limit << " FPS.";
        if (!steam_id.empty()) {
          if (session_steam_direct_launch) {
            BOOST_LOG(info) << "Steam MangoHUD handoff delegated for app "
                            << steam_id << ".";
          } else {
            if (!write_state("mangohud", config::frame_limiter.mangohud_always_show_graph)) {
              BOOST_LOG(warning) << "Could not write the Steam MangoHUD handoff state for app "
                                 << steam_id << ".";
            } else {
              BOOST_LOG(info) << "Steam MangoHUD handoff ready for app " << steam_id
                              << "; the direct game command will apply the stream limit after inherited Steam Launch Options.";
            }
          }
        }
      }
    } else {
      // The environment outlives launches: remove the overrides of an earlier MangoHUD launch
      disable_mangohud();
    }

    if (!steam_id.empty() && !session_steam_direct_launch &&
        (wayland_hdr_compatibility.enabled || config::input.proton_dualsense_compatibility)) {
      // A Steam URI is only a handoff to its already-running daemon. Prepare
      // the session-owned Proton hook before its launch commands run, or the
      // daemon would spawn the game with its old environment.
      frame_limiter_streaming_start(
        frame_limiter_owner::application,
        mangohud_stream_policy,
        {.color_mode = source_hdr ? proton_color_mode::hdr :
                                    (session.prefer_sdr_10bit ? proton_color_mode::sdr10 : proton_color_mode::sdr),
         .wayland_hdr_compatibility = wayland_hdr_compatibility.enabled}
      );
      BOOST_LOG(debug) << "Global Proton compatibility hook prepared before the running Steam handoff.";
    }
    return result;
  }
}  // namespace platf
