#include "src/managed_app_focus.h"

#include "src/rust_games.h"

#include <atomic>
#include <condition_variable>
#include <cstring>
#include <mutex>
#include <thread>

namespace managed_app_focus {
  namespace {
    std::string get_window_identity(std::uint64_t window) {
      DWORD pid = 0;
      GetWindowThreadProcessId(reinterpret_cast<HWND>(window), &pid);
      return std::to_string(pid) + ':' + std::to_string(window);
    }

    class windows_session final: public session {
    public:
      windows_session(target app, policy options):
          worker_([this, app = std::move(app), options] {
            budget remaining(options, budget::clock::now());
            while (!cancelled_ && remaining.active(budget::clock::now())) {
              std::vector<std::uint64_t> windows;
              for (const auto &dir : app.install_dirs) {
                const auto directory = dir.u8string();
                rust_focus_find_game_windows({reinterpret_cast<const char *>(directory.data()), directory.size()}, &windows, [](void *context, const std::uint8_t *data, std::size_t length) {
                  std::uint64_t window = 0;
                  std::memcpy(&window, data, length);
                  static_cast<std::vector<std::uint64_t> *>(context)->push_back(window);
                });
              }
              for (auto window : windows) {
                remaining.observe(get_window_identity(window), budget::clock::now());
              }
              // An expired activation allowance does not invalidate an already
              // focused game. Additional windows must not displace it.
              if (!cancelled_ && std::any_of(windows.begin(), windows.end(), rust_focus_is_foreground)) {
                remaining.confirmed();
              } else {
                for (auto window : windows) {
                  const auto identity = get_window_identity(window);
                  auto cancel = [&] { return cancelled_ || !remaining.can_focus(identity, budget::clock::now()); };
                  if (cancelled_) {
                    break;
                  }
                  if (cancel()) {
                    continue;
                  }
                  const auto is_cancelled = [](void *context) {
                    return (*static_cast<decltype(cancel) *>(context))();
                  };
                  if (rust_focus_activate(window, &cancel, is_cancelled)) {
                    remaining.confirmed();
                    break;
                  }
                }
              }
              std::unique_lock lock(mutex_);
              wake_.wait_for(lock, std::chrono::seconds(1), [this] { return cancelled_.load(); });
            }
          }) {}

      ~windows_session() override {
        cancelled_ = true;
        wake_.notify_all();
        worker_.join();
      }

    private:
      std::atomic_bool cancelled_ {false};
      std::mutex mutex_;
      std::condition_variable wake_;
      std::thread worker_;
    };
  }  // namespace

  std::unique_ptr<session> start(const target &app, policy options) {
    if (!options.enabled() || app.install_dirs.empty()) {
      return {};
    }
    return std::make_unique<windows_session>(app, options);
  }
}  // namespace managed_app_focus
