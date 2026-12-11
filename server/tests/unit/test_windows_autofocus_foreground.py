"""Bounded, deterministic production-code replay. Never calls native Windows APIs.
Extracts the production worker loop and actual focus helpers; substitutes OS ports,
clock/sleep, metadata/discovery order. No application repository writes/builds.
"""
from pathlib import Path
import argparse
import subprocess
import tempfile

from test_managed_app_focus_adapters import block


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--repo',type=Path,default=Path(__file__).resolve().parents[2])
    parser.add_argument('--compiler',default='g++')
    args=parser.parse_args()
    root=args.repo.resolve()
    utils=(root/'src/platform/windows/focus_utils.cpp').read_text()
    worker=(root/'src/platform/windows/managed_app_focus.cpp').read_text()
    markers=['bool is_candidate_window(','bool try_focus_hwnd(','static bool is_eligible_game_window(','bool confirm_foreground_pid(','HWND find_foreground_game_window(','std::string window_identity(','bool focus_game_window(']
    production='\n'.join(block(utils,m) for m in markers).replace('std::this_thread::sleep_for','fake_sleep')
    loop=block(worker,'while (!cancelled_').replace('budget::clock::now()','test_now')
    source=r'''
    #include "src/managed_app_focus.h"
    #include <algorithm>
    #include <atomic>
    #include <cassert>
    #include <functional>
    #include <iostream>
    #include <map>
    #include <mutex>
    #include <vector>
    using namespace std::chrono_literals;
    using DWORD=uint32_t;using HWND=void*;
    using BOOL=int;using HRESULT=long;using HMODULE=void*;using PVOID=void*;
    #define WINAPI
    constexpr int GW_OWNER=4,SW_RESTORE=9,SWP_NOMOVE=2,SWP_NOSIZE=1,MONITOR_DEFAULTTONULL=0;
    constexpr BOOL TRUE=1,FALSE=0;
    HWND H(uintptr_t n){return reinterpret_cast<HWND>(n);}
    HWND HWND_TOPMOST=H(9998),HWND_NOTOPMOST=H(9999);
    auto start=managed_app_focus::budget::clock::time_point(1h);
    auto test_now=start;
    HWND foreground=0;
    std::vector<HWND> offered;
    int focus_calls=0;
    struct RECT{long left,top,right,bottom;};
    struct Window{DWORD pid;bool visible=true,owned=false,minimized=false,cloaked=false,onmonitor=true,validrect=true;};
    std::map<HWND,Window> windows;
    std::vector<std::string> effects;
    HWND GetForegroundWindow(){return foreground;}
    DWORD GetWindowThreadProcessId(HWND w,DWORD *pid){if(pid)*pid=windows.at(w).pid;return 1;}
    BOOL IsWindowVisible(HWND w){return windows.at(w).visible;}
    HWND GetWindow(HWND w,int){return windows.at(w).owned?H(9000):nullptr;}
    BOOL IsIconic(HWND w){return windows.at(w).minimized;}
    BOOL GetWindowRect(HWND w,RECT*r){long x=windows.at(w).onmonitor?0:100000;*r={x,0,x+(windows.at(w).validrect?100:0),100};return TRUE;}
    HWND MonitorFromRect(RECT*r,int){return r->left==0?H(1):nullptr;}
    HRESULT dwm(HWND w,DWORD,PVOID p,DWORD){*static_cast<DWORD*>(p)=windows.at(w).cloaked;return 0;}
    HMODULE LoadLibraryW(const wchar_t*){return H(1);}
    void* GetProcAddress(HMODULE,const char*){return reinterpret_cast<void*>(&dwm);}
    #define SUCCEEDED(x) ((x)>=0)
    DWORD GetCurrentThreadId(){return 2;}
    BOOL AttachThreadInput(DWORD,DWORD,BOOL attach){effects.push_back(attach?"attach:on":"attach:off");return TRUE;}
    BOOL ShowWindow(HWND w,int){windows.at(w).minimized=false;effects.push_back("restore:"+std::to_string(reinterpret_cast<uintptr_t>(w)));return TRUE;}
    BOOL SetWindowPos(HWND,HWND target,int,int,int,int,int){effects.push_back(target==HWND_TOPMOST?"topmost:on":"topmost:off");return TRUE;}
    BOOL SetForegroundWindow(HWND w){++focus_calls;effects.push_back("foreground:"+std::to_string(reinterpret_cast<uintptr_t>(w)));foreground=w;return TRUE;}
    template<class T> void fake_sleep(T){}
    namespace platf::focus {
    std::vector<HWND> discover_game_windows(const std::wstring &){return offered;}
    PRODUCTION
    }
    struct Worker {
     managed_app_focus::policy options{3,15,false};std::atomic<bool> cancelled_{false};std::mutex mutex_;
     struct Wake{int waits=0;template<class A,class B,class C>void wait_for(A&,B,C){test_now+=1s;if(++waits>2000)std::abort();}}wake_;
     void run(){struct{std::vector<std::filesystem::path> install_dirs{"/game"};}app;managed_app_focus::budget remaining(options,start);WORKER_LOOP}
    };
    void clean(){test_now=start;foreground=0;offered.clear();focus_calls=0;windows={{H(11),{7}},{H(12),{7}},{H(21),{8}}};effects.clear();}
    int failures=0;
    void result(const char*name,bool condition){if(!condition)++failures;std::cout<<name<<(condition?" PASS":" FAIL")<<" activations="<<focus_calls<<" final="<<reinterpret_cast<uintptr_t>(foreground)<<" effects=";for(auto&s:effects)std::cout<<s<<",";std::cout<<"\n";}
    int main(){
     clean();offered={H(11),H(12)};foreground=H(12);Worker multi;multi.run();result("managed_same_pid_foreground_preserved",focus_calls==0&&foreground==H(12));
     clean();offered={H(12)};foreground=H(12);Worker single;single.run();result("managed_single_window_stops_after_three_confirmations",focus_calls==0&&test_now==start+3s);
     for(int kind=0;kind<4;++kind){clean();auto&w=windows[H(11)];if(kind==0)w.cloaked=true;if(kind==1)w.minimized=true;if(kind==2)w.onmonitor=false;if(kind==3)w.validrect=false;offered={H(11)};bool accepted=platf::focus::focus_game_window(H(11),{});result("ineligible_target_no_activation",!accepted&&effects.empty()&&focus_calls==0);}
     return failures?1:0;
    }
    '''.replace('PRODUCTION',production).replace('WORKER_LOOP',loop)
    with tempfile.TemporaryDirectory(prefix='windows-autofocus-foreground-') as directory:
        cpp=Path(directory)/'production_replay.cpp';cpp.write_text(source)
        exe=Path(directory)/'production_replay'
        subprocess.run([args.compiler,'-std=c++23','-O0','-pthread','-I',str(root),str(cpp),'-o',str(exe)],check=True)
        subprocess.run([str(exe)],check=True)


if __name__ == "__main__":
    main()
