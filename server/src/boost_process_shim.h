/**
 * @file src/boost_process_shim.h
 * @brief Minimal compatibility layer that maps our Boost.Process usage onto v2.
 */
#pragma once

#ifdef _WIN32
  #include <WinSock2.h>
#endif

#include <boost/algorithm/string/predicate.hpp>
#include <boost/asio/system_executor.hpp>
#include <boost/process/v2/environment.hpp>
#include <boost/process/v2/process.hpp>
#ifndef _WIN32
  #include <boost/process/v2/posix/default_launcher.hpp>
  #include <boost/process/v2/start_dir.hpp>
  #include <boost/process/v2/stdio.hpp>
#endif
#include <algorithm>
#include <boost/filesystem/path.hpp>
#include <boost/system/error_code.hpp>
#include <boost/system/system_error.hpp>
#include <filesystem>
#include <mutex>
#include <optional>
#include <set>
#include <string>
#include <string_view>
#include <system_error>
#include <type_traits>
#include <vector>

#ifdef _WIN32
  #include <processthreadsapi.h>
  #include <Windows.h>
#else
  #include <cerrno>
  #include <csignal>
  #include <sys/wait.h>
  #include <unistd.h>
#endif

namespace boost_process_shim {

  namespace v2 = boost::process::v2;
  using process_environment_t = v2::process_environment;

  using pid_t = v2::pid_type;

  namespace detail {
#ifndef _WIN32
    struct detached_children_t {
      std::mutex mutex;
      std::set<pid_t> pids;
    };

    inline detached_children_t &detached_children() {
      static detached_children_t children;
      return children;
    }

    inline bool externally_reaped(const boost::system::error_code &ec) {
      return ec == boost::system::errc::no_child_process;
    }
#else
    inline bool externally_reaped(const boost::system::error_code &) {
      return false;
    }
#endif

    inline std::string to_utf8(const std::wstring &input) {
#ifdef _WIN32
      if (input.empty()) {
        return {};
      }
      int required = WideCharToMultiByte(CP_UTF8, 0, input.data(), (int) input.size(), nullptr, 0, nullptr, nullptr);
      if (required <= 0) {
        return {};
      }
      std::string output;
      output.resize((size_t) required);
      WideCharToMultiByte(CP_UTF8, 0, input.data(), (int) input.size(), output.data(), required, nullptr, nullptr);
      return output;
#else
      (void) input;
      return {};
#endif
    }

    inline std::wstring from_utf8(const std::string &input) {
#ifdef _WIN32
      if (input.empty()) {
        return {};
      }
      int required = MultiByteToWideChar(CP_UTF8, 0, input.data(), (int) input.size(), nullptr, 0);
      if (required <= 0) {
        return {};
      }
      std::wstring output;
      output.resize((size_t) required);
      MultiByteToWideChar(CP_UTF8, 0, input.data(), (int) input.size(), output.data(), required);
      return output;
#else
      (void) input;
      return {};
#endif
    }

    template<typename Char>
    inline bool names_equal(const std::basic_string<Char> &lhs, const std::basic_string<Char> &rhs) {
#ifdef _WIN32
      return boost::iequals(lhs, rhs);
#else
      return lhs == rhs;
#endif
    }
  }  // namespace detail

  template<typename Char>
  struct env_entry {
    std::basic_string<Char> name;
    std::basic_string<Char> value;

    const std::basic_string<Char> &get_name() const {
      return name;
    }

    std::basic_string<Char> to_string() const {
      return value;
    }

    void assign(const std::basic_string<Char> &val) {
      value = val;
    }

    void clear() {
      value.clear();
    }
  };

  template<typename Char>
  class env_value_ref {
  public:
    explicit env_value_ref(env_entry<Char> &entry):
        _entry(entry) {
    }

    env_value_ref &operator=(const std::basic_string<Char> &value) {
      _entry.value = value;
      return *this;
    }

    env_value_ref &operator=(const Char *value) {
      if (value) {
        _entry.value = value;
      } else {
        _entry.value.clear();
      }
      return *this;
    }

    void assign(const std::basic_string<Char> &value) {
      _entry.assign(value);
    }

    void clear() {
      _entry.clear();
    }

    std::basic_string<Char> to_string() const {
      return _entry.to_string();
    }

    const std::basic_string<Char> &get_name() const {
      return _entry.get_name();
    }

  private:
    env_entry<Char> &_entry;
  };

  template<typename Char>
  class basic_environment {
  public:
    using entry = env_entry<Char>;
    using iterator = typename std::vector<entry>::iterator;
    using const_iterator = typename std::vector<entry>::const_iterator;

    basic_environment() = default;

    static basic_environment current() {
      basic_environment env;
#ifdef _WIN32
      if constexpr (std::is_same_v<Char, wchar_t>) {
        for (auto kvp : v2::environment::current()) {
          env._entries.push_back(entry {kvp.key().wstring(), kvp.value().wstring()});
        }
      } else {
        for (auto kvp : v2::environment::current()) {
          auto name = kvp.key().wstring();
          auto value = kvp.value().wstring();
          env._entries.push_back(entry {detail::to_utf8(name), detail::to_utf8(value)});
        }
      }
#else
      for (auto kvp : v2::environment::current()) {
        env._entries.push_back(entry {kvp.key().string(), kvp.value().string()});
      }
#endif
      return env;
    }

    env_value_ref<Char> operator[](const std::basic_string<Char> &name) {
      return env_value_ref<Char>(find_or_create(name));
    }

    env_value_ref<Char> operator[](const Char *name) {
      return (*this)[std::basic_string<Char>(name ? name : std::basic_string<Char>())];
    }

    iterator begin() {
      return _entries.begin();
    }

    iterator end() {
      return _entries.end();
    }

    const_iterator begin() const {
      return _entries.begin();
    }

    const_iterator end() const {
      return _entries.end();
    }

    const_iterator cbegin() const {
      return _entries.cbegin();
    }

    const_iterator cend() const {
      return _entries.cend();
    }

    process_environment_t to_process_environment() const {
      if constexpr (std::is_same_v<Char, wchar_t>) {
        std::vector<std::wstring> env_buffer;
        env_buffer.reserve(_entries.size());
        for (const auto &entry : _entries) {
          env_buffer.push_back(entry.get_name() + L"=" + entry.to_string());
        }
        return process_environment_t(env_buffer);
      } else {
#ifdef _WIN32
        std::vector<std::wstring> env_buffer;
        env_buffer.reserve(_entries.size());
        for (const auto &entry : _entries) {
          env_buffer.push_back(detail::from_utf8(entry.get_name()) + L"=" + detail::from_utf8(entry.to_string()));
        }
        return process_environment_t(env_buffer);
#else
        // process_environment's string-range overload stores pointers into the
        // supplied strings. Those strings are local to this function, so the
        // pointers would dangle before the child is spawned. A pair range is
        // not convertible to Boost's string view and therefore selects the
        // overload that copies entries into the process_environment instance.
        std::vector<std::pair<std::string, std::string>> env_buffer;
        env_buffer.reserve(_entries.size());
        for (const auto &entry : _entries) {
          env_buffer.emplace_back(entry.get_name(), entry.to_string());
        }
        return v2::process_environment(env_buffer);
#endif
      }
    }

  private:
    entry *find_entry(const std::basic_string<Char> &name) {
      auto it = std::find_if(_entries.begin(), _entries.end(), [&](const auto &item) {
        return detail::names_equal(item.name, name);
      });
      if (it == _entries.end()) {
        return nullptr;
      }
      return &(*it);
    }

    entry &find_or_create(const std::basic_string<Char> &name) {
      if (auto *found = find_entry(name)) {
        return *found;
      }
      _entries.push_back(entry {name, {}});
      return _entries.back();
    }

    std::vector<entry> _entries;
  };

  using environment = basic_environment<char>;
  using native_environment = environment;
#ifdef _WIN32
  using wenvironment = basic_environment<wchar_t>;
#endif

  class child {
  public:
    child() = default;

    explicit child(v2::process proc):
        _proc(std::move(proc)) {
    }

    explicit child(pid_t pid) {
      _proc.emplace(boost::asio::system_executor(), pid);
    }

    child(child &&) noexcept = default;
    child &operator=(child &&) noexcept = default;
    child(const child &) = delete;
    child &operator=(const child &) = delete;

    bool running() {
      if (!_proc) {
        return false;
      }
      boost::system::error_code ec;
      const auto res = running_impl(ec);
      if (ec && !detail::externally_reaped(ec)) {
        throw boost::system::system_error(ec, "running failed");
      }
      return res;
    }

    bool running(std::error_code &ec) {
      if (!_proc) {
        ec = std::make_error_code(std::errc::invalid_argument);
        return false;
      }
      boost::system::error_code bec;
      auto res = running_impl(bec);
      ec = std::error_code(bec.value(), bec.category());
      return res;
    }

    int wait(std::error_code &ec) {
      if (!_proc) {
        ec = std::make_error_code(std::errc::invalid_argument);
        return -1;
      }
      boost::system::error_code bec;
      auto res = wait_impl(bec);
      ec = std::error_code(bec.value(), bec.category());
      return res;
    }

    int wait() {
      if (_proc) {
        boost::system::error_code ec;
        const auto res = wait_impl(ec);
        if (ec && !detail::externally_reaped(ec)) {
          throw boost::system::system_error(ec, "wait failed");
        }
        return res;
      }
      return 0;
    }

    int exit_code() const {
      if (!_proc) {
        return 0;
      }
      return _externally_reaped ? -1 : _proc->exit_code();
    }

    v2::native_exit_code_type native_exit_code() const {
      if (!_proc) {
        return {};
      }
      return _externally_reaped ? static_cast<v2::native_exit_code_type>(-1) : _proc->native_exit_code();
    }

    pid_t id() const {
      if (!_proc) {
        return 0;
      }
      return _proc->id();
    }

    void detach() {
      if (_proc) {
#ifndef _WIN32
        auto &children = detail::detached_children();
        std::lock_guard lock {children.mutex};
        if (!_externally_reaped && _proc->id() > 0 && v2::process_is_running(_proc->native_exit_code())) {
          children.pids.insert(_proc->id());
        }
#endif
        _proc->detach();
        _proc.reset();
      }
    }

    bool valid() const {
      return _proc.has_value() && _proc->is_open();
    }

    explicit operator bool() const {
      return valid();
    }

    /** Reap only relinquished children; never steal another owner's wait status. */
    static void reap_detached() {
#ifndef _WIN32
      auto &children = detail::detached_children();
      std::lock_guard lock {children.mutex};
      for (auto child = children.pids.begin(); child != children.pids.end();) {
        const auto waited = ::waitpid(*child, nullptr, WNOHANG);
        if (waited > 0 || (waited < 0 && errno == ECHILD)) {
          child = children.pids.erase(child);
        } else {
          ++child;
        }
      }
#endif
    }

  private:
    bool running_impl(boost::system::error_code &ec) {
      if (_externally_reaped) {
        ec = make_error_code(boost::system::errc::no_child_process);
        return false;
      }
      const auto result = _proc->running(ec);
      _externally_reaped = detail::externally_reaped(ec);
      return result;
    }

    int wait_impl(boost::system::error_code &ec) {
      if (_externally_reaped) {
        ec = make_error_code(boost::system::errc::no_child_process);
        return -1;
      }
      const auto result = _proc->wait(ec);
      _externally_reaped = detail::externally_reaped(ec);
      return _externally_reaped ? -1 : result;
    }

    // ECHILD proves termination, but the exit status belongs to the external
    // reaper. Keep it unknown so auto-detach/preparation never infer success.
    bool _externally_reaped {false};
    std::optional<v2::process> _proc;
  };

  namespace this_process {
    inline environment env() {
      return environment::current();
    }

#ifdef _WIN32
    inline wenvironment wenv() {
      return wenvironment::current();
    }
#endif
  }  // namespace this_process

  inline std::filesystem::path search_path(const std::string &filename) {
    auto p = v2::environment::find_executable(filename);
    return std::filesystem::path(p.string());
  }

}  // namespace boost_process_shim
