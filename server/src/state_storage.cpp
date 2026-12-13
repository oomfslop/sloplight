#include "state_storage.h"

#include "config.h"
#include "logging.h"
#include "rust.h"
#include "utility.h"

#include <algorithm>
#include <boost/property_tree/json_parser.hpp>
#include <boost/property_tree/ptree.hpp>
#include <cmath>
#include <cwctype>
#include <filesystem>
#include <mutex>
#include <set>
#include <sstream>
#include <string>
#include <string_view>

#ifdef _WIN32
  #include <winsock2.h>
  #include <Windows.h>
  #include <AclAPI.h>
#endif

using namespace std::literals;

namespace statefile {
  namespace {
    namespace fs = std::filesystem;
    namespace pt = boost::property_tree;

    pt::ptree &ensure_root(pt::ptree &tree) {
      auto it = tree.find("root");
      if (it == tree.not_found()) {
        auto inserted = tree.insert(tree.end(), std::make_pair(std::string("root"), pt::ptree {}));
        return inserted->second;
      }
      return it->second;
    }

    json_load_result_e load_tree(const std::string &path, pt::ptree &tree, bool for_update) {
      const auto state_paths = paths();
      std::string json;
      const auto result = static_cast<json_load_result_e>(rust_state_load(&state_paths, path.c_str(), for_update, &json, rust_write_string));
      std::istringstream input(json);
      tree = {};
      pt::read_json(input, tree);
      return result;
    }

#ifdef _WIN32
    bool path_exists_or_may_be_access_denied(const fs::path &path) {
      if (path.empty()) {
        return false;
      }

      const auto wide_path = path.wstring();
      const DWORD attributes = GetFileAttributesW(wide_path.c_str());
      if (attributes != INVALID_FILE_ATTRIBUTES) {
        return true;
      }

      switch (GetLastError()) {
        case ERROR_FILE_NOT_FOUND:
        case ERROR_PATH_NOT_FOUND:
        case ERROR_INVALID_NAME:
          return false;
        default:
          // Access-denied and sharing failures are exactly the cases this
          // repair path is meant to address. Try the ACL API anyway.
          return true;
      }
    }

    void clear_readonly_attribute(const fs::path &path) {
      if (path.empty()) {
        return;
      }
      const auto wide_path = path.wstring();
      const DWORD attributes = GetFileAttributesW(wide_path.c_str());
      if (attributes == INVALID_FILE_ATTRIBUTES || !(attributes & FILE_ATTRIBUTE_READONLY)) {
        return;
      }
      if (SetFileAttributesW(wide_path.c_str(), attributes & ~static_cast<DWORD>(FILE_ATTRIBUTE_READONLY))) {
        BOOST_LOG(debug) << "statefile: cleared read-only attribute on "sv << path.string();
      } else {
        BOOST_LOG(warning) << "statefile: failed to clear read-only attribute on "sv << path.string()
                           << " (error="sv << GetLastError() << ')';
      }
    }

    bool set_token_privilege(LPCWSTR privilege_name, bool enable) {
      HANDLE raw_token = nullptr;
      if (!OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &raw_token)) {
        return false;
      }
      auto close_token = util::fail_guard([&raw_token]() {
        if (raw_token) {
          CloseHandle(raw_token);
        }
      });

      LUID luid;
      if (!LookupPrivilegeValueW(nullptr, privilege_name, &luid)) {
        return false;
      }
      TOKEN_PRIVILEGES privileges {};
      privileges.PrivilegeCount = 1;
      privileges.Privileges[0].Luid = luid;
      privileges.Privileges[0].Attributes = enable ? SE_PRIVILEGE_ENABLED : 0;
      if (!AdjustTokenPrivileges(raw_token, FALSE, &privileges, sizeof(privileges), nullptr, nullptr)) {
        return false;
      }
      return GetLastError() == ERROR_SUCCESS;
    }

    // Last-resort recovery: a botched upgrade can leave a config/state file owned by
    // a foreign account with a DACL the service cannot rewrite. The streaming host
    // runs as LocalSystem, so granting it ownership lets the inheritance reset retry
    // succeed. Best-effort and scoped to our own config paths. The required privileges
    // are enabled only for the duration of the ownership change, not process-wide.
    bool take_ownership_as_system(const fs::path &path) {
      const bool restore_enabled = set_token_privilege(L"SeRestorePrivilege", true);
      const bool take_enabled = set_token_privilege(L"SeTakeOwnershipPrivilege", true);
      auto disable_privileges = util::fail_guard([&]() {
        if (restore_enabled) {
          set_token_privilege(L"SeRestorePrivilege", false);
        }
        if (take_enabled) {
          set_token_privilege(L"SeTakeOwnershipPrivilege", false);
        }
      });
      if (!restore_enabled && !take_enabled) {
        return false;
      }

      alignas(DWORD) BYTE sid_buffer[SECURITY_MAX_SID_SIZE];
      DWORD sid_size = sizeof(sid_buffer);
      if (!CreateWellKnownSid(WinLocalSystemSid, nullptr, sid_buffer, &sid_size)) {
        return false;
      }

      const auto wide_path = path.wstring();
      const DWORD status = SetNamedSecurityInfoW(
        const_cast<LPWSTR>(wide_path.c_str()),
        SE_FILE_OBJECT,
        OWNER_SECURITY_INFORMATION,
        sid_buffer,
        nullptr,
        nullptr,
        nullptr
      );
      if (status != ERROR_SUCCESS) {
        BOOST_LOG(warning) << "statefile: failed to take ownership of "sv << path.string()
                           << " (error="sv << status << ')';
        return false;
      }
      BOOST_LOG(info) << "statefile: took ownership of "sv << path.string() << " to repair permissions"sv;
      return true;
    }

    bool enable_acl_inheritance_once(const fs::path &path) {
      const auto wide_path = path.wstring();
      PSECURITY_DESCRIPTOR security_descriptor = nullptr;
      PACL current_dacl = nullptr;
      DWORD status = GetNamedSecurityInfoW(
        const_cast<LPWSTR>(wide_path.c_str()),
        SE_FILE_OBJECT,
        DACL_SECURITY_INFORMATION,
        nullptr,
        nullptr,
        &current_dacl,
        nullptr,
        &security_descriptor
      );
      auto free_security_descriptor = util::fail_guard([&security_descriptor]() {
        if (security_descriptor) {
          LocalFree(security_descriptor);
        }
      });

      if (status == ERROR_SUCCESS && current_dacl) {
        status = SetNamedSecurityInfoW(
          const_cast<LPWSTR>(wide_path.c_str()),
          SE_FILE_OBJECT,
          DACL_SECURITY_INFORMATION | UNPROTECTED_DACL_SECURITY_INFORMATION,
          nullptr,
          nullptr,
          current_dacl,
          nullptr
        );
        if (status == ERROR_SUCCESS) {
          BOOST_LOG(debug) << "statefile: restored inherited ACLs for "sv << path.string();
          return true;
        }

        BOOST_LOG(warning) << "statefile: failed to restore inherited ACLs for "sv << path.string()
                           << " (error="sv << status << ')';
        return false;
      }
      if (status == ERROR_SUCCESS) {
        status = ERROR_INVALID_ACL;
      }

      // If the current DACL cannot be read, do not pass a null DACL together
      // with DACL_SECURITY_INFORMATION. Only try to clear the protected-DACL
      // bit; this avoids accidentally granting Everyone full access.
      const DWORD unprotect_status = SetNamedSecurityInfoW(
        const_cast<LPWSTR>(wide_path.c_str()),
        SE_FILE_OBJECT,
        UNPROTECTED_DACL_SECURITY_INFORMATION,
        nullptr,
        nullptr,
        nullptr,
        nullptr
      );
      if (unprotect_status == ERROR_SUCCESS) {
        BOOST_LOG(debug) << "statefile: restored inherited ACLs for "sv << path.string();
        return true;
      }

      BOOST_LOG(warning) << "statefile: failed to inspect/restore inherited ACLs for "sv << path.string()
                         << " (get_error="sv << status << ", set_error="sv << unprotect_status << ')';
      return false;
    }

    bool enable_acl_inheritance(const fs::path &path) {
      if (!path_exists_or_may_be_access_denied(path)) {
        return false;
      }

      // A read-only attribute blocks atomic replaces independently of the DACL, so
      // clear it whenever we touch a config path during repair.
      clear_readonly_attribute(path);

      if (enable_acl_inheritance_once(path)) {
        return true;
      }

      // The DACL could not be read or rewritten (likely foreign ownership). Take
      // ownership as SYSTEM and retry once before giving up.
      if (take_ownership_as_system(path) && enable_acl_inheritance_once(path)) {
        BOOST_LOG(info) << "statefile: repaired ACLs for "sv << path.string() << " after taking ownership"sv;
        return true;
      }
      return false;
    }

    std::wstring normalized_path_key(fs::path path) {
      path = fs::absolute(path).lexically_normal();
      path.make_preferred();

      auto key = path.wstring();
      std::transform(key.begin(), key.end(), key.begin(), [](wchar_t ch) {
        return static_cast<wchar_t>(std::towlower(ch));
      });
      return key;
    }

    bool path_is_at_or_under(const fs::path &candidate, const fs::path &root) {
      if (candidate.empty() || root.empty()) {
        return false;
      }

      try {
        auto candidate_key = normalized_path_key(candidate);
        auto root_key = normalized_path_key(root);
        while (root_key.size() > 3 && (root_key.back() == L'\\' || root_key.back() == L'/')) {
          root_key.pop_back();
        }

        if (candidate_key == root_key) {
          return true;
        }

        if (candidate_key.size() <= root_key.size() || candidate_key.compare(0, root_key.size(), root_key) != 0) {
          return false;
        }

        const wchar_t separator = candidate_key[root_key.size()];
        return separator == L'\\' || separator == L'/';
      } catch (const std::exception &e) {
        BOOST_LOG(warning) << "statefile: failed to normalize ACL repair path "
                           << candidate.string() << " under " << root.string()
                           << ": "sv << e.what();
        return false;
      }
    }

    void add_root_from_file(std::set<fs::path> &roots, const std::string &path) {
      if (path.empty()) {
        return;
      }

      fs::path candidate {path};
      const auto parent = candidate.parent_path();
      if (!parent.empty()) {
        roots.insert(parent);
      }
    }

    bool is_in_any_root(const fs::path &path, const std::set<fs::path> &roots) {
      return std::any_of(roots.begin(), roots.end(), [&](const fs::path &root) {
        return path_is_at_or_under(path, root);
      });
    }

    void add_file_if_in_root(std::set<fs::path> &files, const std::set<fs::path> &roots, const std::string &path) {
      if (path.empty()) {
        return;
      }

      fs::path candidate {path};
      if (is_in_any_root(candidate, roots)) {
        files.insert(candidate);
      }
    }
#endif

  }  // namespace

  std::mutex &state_mutex() {
    static std::mutex mutex;
    return mutex;
  }

  const std::string &sunshine_state_path() {
    return config::nvhttp.file_state;
  }

  const std::string &vibeshine_state_path() {
    if (!config::nvhttp.vibeshine_file_state.empty()) {
      return config::nvhttp.vibeshine_file_state;
    }
    return config::nvhttp.file_state;
  }

  rust_state_paths_t paths() {
    return {sunshine_state_path().c_str(), vibeshine_state_path().c_str(), config::sunshine.credentials_file.c_str()};
  }

  void write_json_atomic(const std::string &path, const pt::ptree &tree) {
    std::ostringstream json;
    pt::write_json(json, tree);
    const auto state_paths = paths();
    if (const auto error = rust_state_write(&state_paths, path.c_str(), json.str().c_str())) {
      throw std::runtime_error(error);
    }
  }

  json_load_result_e load_json(const std::string &path, pt::ptree &tree) {
    return load_tree(path, tree, false);
  }

  bool load_json_for_update(const std::string &path, pt::ptree &tree) {
    return load_tree(path, tree, true) != json_load_result_e::failed;
  }

  bool recover_credentials() {
    std::lock_guard<std::mutex> lock(state_mutex());
    const auto state_paths = paths();
    return rust_state_recover_credentials(&state_paths);
  }

  bool secure_private_directory(const std::string &path) {
#ifdef _WIN32
    if (path.empty()) {
      return false;
    }
    fs::path dir(path);
    std::error_code ec;
    if (!fs::exists(dir, ec) || !fs::is_directory(dir, ec)) {
      return false;
    }
    const auto wide_path = dir.wstring();
    const DWORD attributes = GetFileAttributesW(wide_path.c_str());
    if (attributes == INVALID_FILE_ATTRIBUTES || (attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0) {
      return false;
    }

    clear_readonly_attribute(dir);

    // Build an explicit, NON-inherited DACL granting full control to LocalSystem and
    // the local Administrators group only. Applied with PROTECTED_DACL so no
    // %ProgramFiles% "Users:(RX)" ACE can cascade in and expose the TLS private key.
    alignas(DWORD) BYTE system_sid[SECURITY_MAX_SID_SIZE];
    alignas(DWORD) BYTE admins_sid[SECURITY_MAX_SID_SIZE];
    DWORD system_size = sizeof(system_sid);
    DWORD admins_size = sizeof(admins_sid);
    if (!CreateWellKnownSid(WinLocalSystemSid, nullptr, system_sid, &system_size) ||
        !CreateWellKnownSid(WinBuiltinAdministratorsSid, nullptr, admins_sid, &admins_size)) {
      return false;
    }

    // Always include the current process user so the running host never loses access
    // to its own credentials (e.g. sunshine.exe run directly as a non-admin user). When
    // running as the LocalSystem service this is the SYSTEM SID (already granted), so no
    // additional non-admin principal is added.
    alignas(TOKEN_USER) BYTE token_user_buf[SECURITY_MAX_SID_SIZE + sizeof(TOKEN_USER) + 16];
    PSID user_sid = nullptr;
    HANDLE process_token = nullptr;
    if (!OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &process_token)) {
      return false;
    }
    DWORD token_len = 0;
    const bool token_user_ok = GetTokenInformation(
      process_token,
      TokenUser,
      token_user_buf,
      sizeof(token_user_buf),
      &token_len
    );
    CloseHandle(process_token);
    if (!token_user_ok) {
      return false;
    }
    PSID candidate = reinterpret_cast<TOKEN_USER *>(token_user_buf)->User.Sid;
    if (!candidate || !IsValidSid(candidate)) {
      return false;
    }
    if (!EqualSid(candidate, system_sid)) {
      user_sid = candidate;
    }

    EXPLICIT_ACCESS_W entries[3] {};
    ULONG entry_count = 0;
    const auto add_full_control = [&](PSID sid, TRUSTEE_TYPE trustee_type) {
      entries[entry_count].grfAccessPermissions = FILE_ALL_ACCESS;
      entries[entry_count].grfAccessMode = SET_ACCESS;
      entries[entry_count].grfInheritance = SUB_CONTAINERS_AND_OBJECTS_INHERIT;
      entries[entry_count].Trustee.TrusteeForm = TRUSTEE_IS_SID;
      entries[entry_count].Trustee.TrusteeType = trustee_type;
      entries[entry_count].Trustee.ptstrName = reinterpret_cast<LPWSTR>(sid);
      ++entry_count;
    };
    add_full_control(system_sid, TRUSTEE_IS_USER);
    add_full_control(admins_sid, TRUSTEE_IS_GROUP);
    if (user_sid) {
      add_full_control(user_sid, TRUSTEE_IS_UNKNOWN);
    }

    PACL new_dacl = nullptr;
    if (SetEntriesInAclW(entry_count, entries, nullptr, &new_dacl) != ERROR_SUCCESS || !new_dacl) {
      return false;
    }
    auto free_dacl = util::fail_guard([&new_dacl]() {
      if (new_dacl) {
        LocalFree(new_dacl);
      }
    });

    const DWORD info = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
    DWORD status = SetNamedSecurityInfoW(
      const_cast<LPWSTR>(wide_path.c_str()),
      SE_FILE_OBJECT,
      info,
      nullptr,
      nullptr,
      new_dacl,
      nullptr
    );
    if (status != ERROR_SUCCESS && take_ownership_as_system(dir)) {
      status = SetNamedSecurityInfoW(
        const_cast<LPWSTR>(wide_path.c_str()),
        SE_FILE_OBJECT,
        info,
        nullptr,
        nullptr,
        new_dacl,
        nullptr
      );
    }
    if (status != ERROR_SUCCESS) {
      BOOST_LOG(warning) << "statefile: failed to harden private directory "sv << dir.string()
                         << " (error="sv << status << ')';
      return false;
    }

    PSECURITY_DESCRIPTOR security_descriptor = nullptr;
    PACL actual_dacl = nullptr;
    const DWORD verify_status = GetNamedSecurityInfoW(
      const_cast<LPWSTR>(wide_path.c_str()),
      SE_FILE_OBJECT,
      DACL_SECURITY_INFORMATION,
      nullptr,
      nullptr,
      &actual_dacl,
      nullptr,
      &security_descriptor
    );
    auto free_security_descriptor = util::fail_guard([&security_descriptor]() {
      if (security_descriptor) {
        LocalFree(security_descriptor);
      }
    });
    SECURITY_DESCRIPTOR_CONTROL control = 0;
    DWORD revision = 0;
    ACL_SIZE_INFORMATION acl_info {};
    bool verified = verify_status == ERROR_SUCCESS &&
                    security_descriptor && actual_dacl &&
                    GetSecurityDescriptorControl(security_descriptor, &control, &revision) &&
                    (control & SE_DACL_PROTECTED) != 0 &&
                    GetAclInformation(actual_dacl, &acl_info, sizeof(acl_info), AclSizeInformation) &&
                    acl_info.AceCount == entry_count;
    if (verified) {
      PSID expected_sids[3] {system_sid, admins_sid, user_sid};
      bool matched_sids[3] {};
      constexpr BYTE expected_ace_flags = CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE;
      for (DWORD ace_index = 0; ace_index < acl_info.AceCount && verified; ++ace_index) {
        void *raw_ace = nullptr;
        if (!GetAce(actual_dacl, ace_index, &raw_ace) || !raw_ace) {
          verified = false;
          break;
        }
        const auto *allowed_ace = static_cast<const ACCESS_ALLOWED_ACE *>(raw_ace);
        if (allowed_ace->Header.AceType != ACCESS_ALLOWED_ACE_TYPE ||
            allowed_ace->Header.AceFlags != expected_ace_flags ||
            allowed_ace->Mask != FILE_ALL_ACCESS) {
          verified = false;
          break;
        }

        PSID ace_sid = const_cast<DWORD *>(&allowed_ace->SidStart);
        if (!IsValidSid(ace_sid)) {
          verified = false;
          break;
        }
        bool matched = false;
        for (ULONG expected_index = 0; expected_index < entry_count; ++expected_index) {
          if (!matched_sids[expected_index] && expected_sids[expected_index] &&
              EqualSid(ace_sid, expected_sids[expected_index])) {
            matched_sids[expected_index] = true;
            matched = true;
            break;
          }
        }
        verified = matched;
      }
      for (ULONG expected_index = 0; expected_index < entry_count && verified; ++expected_index) {
        verified = matched_sids[expected_index];
      }
    }
    if (!verified) {
      BOOST_LOG(warning) << "statefile: private directory ACL verification failed for "sv << dir.string()
                         << " (error="sv << verify_status << ')';
      return false;
    }

    BOOST_LOG(debug) << "statefile: hardened private directory "sv << dir.string();
    return true;
#else
    (void) path;
    return true;
#endif
  }

  void repair_config_permissions() {
#ifdef _WIN32
    std::set<fs::path> config_roots;
    std::set<fs::path> config_files;

    add_root_from_file(config_roots, config::nvhttp.file_state);
    add_root_from_file(config_roots, config::nvhttp.vibeshine_file_state);

    add_file_if_in_root(config_files, config_roots, config::sunshine.config_file);
    add_file_if_in_root(config_files, config_roots, config::stream.file_apps);
    add_file_if_in_root(config_files, config_roots, config::nvhttp.file_state);
    add_file_if_in_root(config_files, config_roots, config::nvhttp.vibeshine_file_state);
    if (!config::nvhttp.vibeshine_file_state.empty()) {
      add_file_if_in_root(config_files, config_roots, config::nvhttp.vibeshine_file_state + ".bak");
    }
    add_file_if_in_root(config_files, config_roots, config::sunshine.credentials_file);

    static constexpr std::string_view known_config_files[] {
      "sunshine_state.json"sv,
      "sunshine_state.json.bak"sv,
      "vibeshine_state.json"sv,
      "vibeshine_state.json.bak"sv,
      "sunshine.conf"sv,
      "apps.json"sv,
    };

    for (const auto &dir : config_roots) {
      enable_acl_inheritance(dir);
      for (const auto name : known_config_files) {
        config_files.insert(dir / std::string {name});
      }
    }

    for (const auto &path : config_files) {
      enable_acl_inheritance(path);
    }

    // Re-harden the private credentials directory (host TLS key) so that re-enabling
    // inheritance above cannot cascade a Users:(RX) ACE into it, and so an upgrade
    // that skipped the installer's icacls hardening is still secured at startup.
    for (const auto &dir : config_roots) {
      (void) secure_private_directory((dir / "credentials").string());
    }
#endif
  }

  void migrate_recent_state_keys() {
    static std::once_flag migration_once;
    std::call_once(migration_once, [] {
      std::lock_guard<std::mutex> guard(state_mutex());
      const auto state_paths = paths();
      rust_state_migrate_recent_keys(&state_paths);
    });
  }

  void save_snapshot_exclude_devices(const std::vector<std::string> &devices) {
    migrate_recent_state_keys();
    const auto &path_str = vibeshine_state_path();
    if (path_str.empty()) {
      BOOST_LOG(warning) << "statefile: cannot save snapshot exclusions - vibeshine state path is empty";
      return;
    }

    std::lock_guard<std::mutex> guard(state_mutex());

    pt::ptree root;
    if (!load_json_for_update(path_str, root)) {
      return;
    }

    // Build the exclusion list as a property tree array
    pt::ptree exclusions_pt;
    for (const auto &device_id : devices) {
      if (!device_id.empty()) {
        pt::ptree item;
        item.put_value(device_id);
        exclusions_pt.push_back({"", item});
      }
    }

    auto &root_node = ensure_root(root);
    root_node.put_child("snapshot_exclude_devices", exclusions_pt);

    try {
      write_json_atomic(path_str, root);
    } catch (const std::exception &e) {
      BOOST_LOG(error) << "statefile: failed to write "sv << path_str << ": "sv << e.what();
      return;
    }
    BOOST_LOG(info) << "statefile: persisted " << devices.size() << " snapshot exclusion device(s) to vibeshine state";
  }

  std::vector<std::string> load_snapshot_exclude_devices() {
    migrate_recent_state_keys();
    const auto &path_str = vibeshine_state_path();
    if (path_str.empty()) {
      return {};
    }

    std::lock_guard<std::mutex> guard(state_mutex());

    pt::ptree root;
    if (load_json(path_str, root) != json_load_result_e::loaded) {
      return {};
    }

    std::vector<std::string> devices;
    try {
      auto root_node_opt = root.get_child_optional("root");
      if (!root_node_opt) {
        return {};
      }
      auto exclusions_opt = root_node_opt->get_child_optional("snapshot_exclude_devices");
      if (!exclusions_opt) {
        return {};
      }
      for (const auto &item : *exclusions_opt) {
        const auto device_id = item.second.get_value<std::string>("");
        if (!device_id.empty()) {
          devices.push_back(device_id);
        }
      }
    } catch (const std::exception &e) {
      BOOST_LOG(warning) << "statefile: failed to parse snapshot exclusions: " << e.what();
    }
    return devices;
  }

  void remember_virtual_display_device(const std::string &device_id) {
    if (device_id.empty()) {
      return;
    }
    migrate_recent_state_keys();
    const auto &path_str = vibeshine_state_path();
    if (path_str.empty()) {
      return;
    }

    std::lock_guard<std::mutex> guard(state_mutex());

    pt::ptree root;
    if (!load_json_for_update(path_str, root)) {
      return;
    }

    auto &root_node = ensure_root(root);
    std::vector<std::string> devices;
    if (auto devices_opt = root_node.get_child_optional("virtual_display_devices")) {
      for (const auto &item : *devices_opt) {
        const auto id = item.second.get_value<std::string>("");
        if (!id.empty()) {
          devices.push_back(id);
        }
      }
    }

    const auto ascii_lower = [](char ch) {
      return (ch >= 'A' && ch <= 'Z') ? static_cast<char>(ch - 'A' + 'a') : ch;
    };
    const auto equals_ci = [&](const std::string &lhs, const std::string &rhs) {
      return lhs.size() == rhs.size() &&
             std::equal(lhs.begin(), lhs.end(), rhs.begin(), [&](char a, char b) {
               return ascii_lower(a) == ascii_lower(b);
             });
    };
    for (const auto &existing : devices) {
      if (equals_ci(existing, device_id)) {
        return;  // already remembered; avoid rewriting the state file
      }
    }

    devices.push_back(device_id);
    constexpr size_t kMaxRememberedVirtualDisplays = 16;
    if (devices.size() > kMaxRememberedVirtualDisplays) {
      devices.erase(devices.begin(), devices.end() - kMaxRememberedVirtualDisplays);
    }

    pt::ptree devices_pt;
    for (const auto &id : devices) {
      pt::ptree item;
      item.put_value(id);
      devices_pt.push_back({"", item});
    }
    root_node.put_child("virtual_display_devices", devices_pt);

    try {
      write_json_atomic(path_str, root);
    } catch (const std::exception &e) {
      BOOST_LOG(error) << "statefile: failed to write "sv << path_str << ": "sv << e.what();
      return;
    }
    BOOST_LOG(info) << "statefile: remembered virtual display device " << device_id
                    << " (" << devices.size() << " total) in vibeshine state";
  }

  std::vector<std::string> load_virtual_display_devices() {
    migrate_recent_state_keys();
    const auto &path_str = vibeshine_state_path();
    if (path_str.empty()) {
      return {};
    }

    std::lock_guard<std::mutex> guard(state_mutex());

    pt::ptree root;
    if (load_json(path_str, root) != json_load_result_e::loaded) {
      return {};
    }

    std::vector<std::string> devices;
    try {
      auto root_node_opt = root.get_child_optional("root");
      if (!root_node_opt) {
        return {};
      }
      auto devices_opt = root_node_opt->get_child_optional("virtual_display_devices");
      if (!devices_opt) {
        return {};
      }
      for (const auto &item : *devices_opt) {
        const auto device_id = item.second.get_value<std::string>("");
        if (!device_id.empty()) {
          devices.push_back(device_id);
        }
      }
    } catch (const std::exception &e) {
      BOOST_LOG(warning) << "statefile: failed to parse virtual display devices: " << e.what();
    }
    return devices;
  }

  void save_display_restore_preference(const bool always_restore_from_golden) {
    migrate_recent_state_keys();
    const auto &path_str = vibeshine_state_path();
    if (path_str.empty()) {
      return;
    }

    std::lock_guard<std::mutex> guard(state_mutex());
    pt::ptree root;
    if (!load_json_for_update(path_str, root)) {
      return;
    }

    auto &root_node = ensure_root(root);
    const auto previous = root_node.get_child_optional("display_restore_prefer_golden");
    if (previous && previous->empty() &&
        previous->data() == (always_restore_from_golden ? "true" : "false")) {
      return;
    }
    root_node.put("display_restore_prefer_golden", always_restore_from_golden);
    try {
      write_json_atomic(path_str, root);
    } catch (const std::exception &e) {
      BOOST_LOG(error) << "statefile: failed to write "sv << path_str << ": "sv << e.what();
    }
  }

  namespace {
    constexpr std::size_t kMaxVirtualDisplayScales = 32;

    bool valid_virtual_display_scale(const double scale) {
      return std::isfinite(scale) && scale >= 0.25 && scale <= 5.0;
    }
  }  // namespace

  void save_virtual_display_guid(const std::string &guid) {
    migrate_recent_state_keys();
    const auto &path_str = vibeshine_state_path();
    if (path_str.empty()) {
      return;
    }

    std::lock_guard<std::mutex> guard(state_mutex());
    pt::ptree tree;
    if (!load_json_for_update(path_str, tree)) {
      return;
    }

    tree.put("root.virtual_display_guid", guid);

    try {
      write_json_atomic(path_str, tree);
    } catch (...) {
    }
  }

  void save_virtual_display_scale(const std::string &identity, const double scale) {
    if (identity.empty() || !valid_virtual_display_scale(scale)) {
      return;
    }
    migrate_recent_state_keys();
    const auto &path_str = vibeshine_state_path();
    if (path_str.empty()) {
      return;
    }

    std::lock_guard<std::mutex> guard(state_mutex());
    pt::ptree root;
    if (!load_json_for_update(path_str, root)) {
      return;
    }

    auto &root_node = ensure_root(root);
    std::vector<std::pair<std::string, double>> scales;
    if (auto scales_node = root_node.get_child_optional("virtual_display_scales")) {
      for (const auto &item : *scales_node) {
        const auto saved_identity = item.second.get_optional<std::string>("identity");
        const auto saved_scale = item.second.get_optional<double>("scale");
        if (saved_identity && saved_scale && !saved_identity->empty() &&
            valid_virtual_display_scale(*saved_scale) && *saved_identity != identity) {
          scales.emplace_back(*saved_identity, *saved_scale);
        }
      }
    }
    scales.emplace_back(identity, scale);
    if (scales.size() > kMaxVirtualDisplayScales) {
      scales.erase(scales.begin(), scales.end() - kMaxVirtualDisplayScales);
    }

    pt::ptree scales_node;
    for (const auto &[saved_identity, saved_scale] : scales) {
      pt::ptree item;
      item.put("identity", saved_identity);
      item.put("scale", saved_scale);
      scales_node.push_back({"", item});
    }
    root_node.put_child("virtual_display_scales", scales_node);
    try {
      write_json_atomic(path_str, root);
    } catch (const std::exception &e) {
      BOOST_LOG(error) << "statefile: failed to persist virtual display scale: " << e.what();
    }
  }

  std::optional<double> load_virtual_display_scale(const std::string &identity) {
    if (identity.empty()) {
      return std::nullopt;
    }
    migrate_recent_state_keys();
    const auto &path_str = vibeshine_state_path();
    if (path_str.empty()) {
      return std::nullopt;
    }

    std::lock_guard<std::mutex> guard(state_mutex());
    pt::ptree root;
    if (load_json(path_str, root) != json_load_result_e::loaded) {
      return std::nullopt;
    }
    try {
      const auto scales_node = root.get_child_optional("root.virtual_display_scales");
      if (!scales_node) {
        return std::nullopt;
      }
      for (auto item = scales_node->rbegin(); item != scales_node->rend(); ++item) {
        const auto saved_identity = item->second.get_optional<std::string>("identity");
        if (!saved_identity || *saved_identity != identity) {
          continue;
        }
        const auto scale = item->second.get_optional<double>("scale");
        return scale && valid_virtual_display_scale(*scale) ?
                 std::make_optional(*scale) :
                 std::nullopt;
      }
    } catch (const std::exception &e) {
      BOOST_LOG(warning) << "statefile: failed to read virtual display scale: " << e.what();
    }
    return std::nullopt;
  }

  bool save_linux_display_snapshot(const std::optional<std::string> &snapshot) {
    if (snapshot && (snapshot->empty() || snapshot->size() > 1024 * 1024)) {
      return false;
    }
    migrate_recent_state_keys();
    const auto &path = vibeshine_state_path();
    if (path.empty()) {
      return false;
    }
    std::lock_guard guard {state_mutex()};
    pt::ptree tree;
    if (!load_json_for_update(path, tree)) {
      return false;
    }
    auto &root = ensure_root(tree);
    if (snapshot) {
      root.put("linux_display_topology", *snapshot);
    } else {
      root.erase("linux_display_topology");
    }
    try {
      write_json_atomic(path, tree);
      return true;
    } catch (const std::exception &storage_error) {
      BOOST_LOG(error) << "statefile: failed to persist Linux display topology: " << storage_error.what();
      return false;
    }
  }

  std::optional<std::string> load_linux_display_snapshot() {
    migrate_recent_state_keys();
    const auto &path = vibeshine_state_path();
    if (path.empty()) {
      return std::nullopt;
    }
    std::lock_guard guard {state_mutex()};
    pt::ptree tree;
    if (load_json(path, tree) != json_load_result_e::loaded) {
      return std::nullopt;
    }
    const auto snapshot = tree.get_optional<std::string>("root.linux_display_topology");
    return snapshot && !snapshot->empty() && snapshot->size() <= 1024 * 1024 ?
             std::make_optional(*snapshot) :
             std::nullopt;
  }

  void clear_virtual_display_scales() {
    migrate_recent_state_keys();
    const auto &path_str = vibeshine_state_path();
    if (path_str.empty()) {
      return;
    }

    std::lock_guard<std::mutex> guard(state_mutex());
    pt::ptree root;
    if (!load_json_for_update(path_str, root)) {
      return;
    }
    auto &root_node = ensure_root(root);
    root_node.erase("virtual_display_scales");
    try {
      write_json_atomic(path_str, root);
    } catch (const std::exception &e) {
      BOOST_LOG(error) << "statefile: failed to clear virtual display scales: " << e.what();
    }
  }

}  // namespace statefile
