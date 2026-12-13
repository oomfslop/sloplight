/**
 * @file src/platform/windows/display_restore_task.h
 * @brief Read restore-task state without changing a user's disabled recovery task.
 */
#pragma once

#include <comdef.h>
#include <taskschd.h>

namespace display_helper {
  enum class restore_task_state_e {
    missing,
    enabled,
    disabled,
    unavailable,
  };

  inline const char *restore_task_state_name(restore_task_state_e state) {
    switch (state) {
      case restore_task_state_e::missing:
        return "missing";
      case restore_task_state_e::enabled:
        return "enabled";
      case restore_task_state_e::disabled:
        return "disabled";
      default:
        return "unavailable";
    }
  }


  inline restore_task_state_e read_restore_task_state(ITaskFolder *folder, const wchar_t *name) {
    IRegisteredTask *task = nullptr;
    const HRESULT found = folder->GetTask(_bstr_t(name), &task);
    if (FAILED(found)) {
      return found == HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND) ||
                 found == HRESULT_FROM_WIN32(ERROR_PATH_NOT_FOUND) ?
               restore_task_state_e::missing :
               restore_task_state_e::unavailable;
    }
    if (!task) {
      return restore_task_state_e::unavailable;
    }
    VARIANT_BOOL enabled = VARIANT_FALSE;
    const HRESULT read = task->get_Enabled(&enabled);
    task->Release();
    if (FAILED(read)) {
      return restore_task_state_e::unavailable;
    }
    return enabled != VARIANT_FALSE ? restore_task_state_e::enabled : restore_task_state_e::disabled;
  }

  inline restore_task_state_e query_restore_task_state() {
    if (FAILED(CoInitializeEx(nullptr, COINIT_MULTITHREADED))) {
      return restore_task_state_e::unavailable;
    }
    auto state = restore_task_state_e::unavailable;
    ITaskService *service = nullptr;
    if (SUCCEEDED(CoCreateInstance(CLSID_TaskScheduler, nullptr, CLSCTX_INPROC_SERVER, IID_ITaskService, (void **) &service))) {
      ITaskFolder *root_folder = nullptr;
      if (SUCCEEDED(service->Connect(_variant_t(), _variant_t(), _variant_t(), _variant_t())) &&
          SUCCEEDED(service->GetFolder(_bstr_t(L"\\"), &root_folder))) {
        state = read_restore_task_state(root_folder, L"VibeshineDisplayRestore");
        root_folder->Release();
      }
      service->Release();
    }
    CoUninitialize();
    return state;
  }
}  // namespace display_helper
