#!/usr/bin/env python3
"""Compile actual app-start admission and terminal bodies.

Process execution is its start admission, then a controlled endpoint. No process,
display, provider or Windows API runs.
"""
import argparse
from pathlib import Path
import subprocess
p=argparse.ArgumentParser()
p.add_argument('--source',type=Path,required=True)
p.add_argument('--build-dir',type=Path,required=True)
p.add_argument('--compiler',default='g++')
p.add_argument('--json-include',default='')
p.add_argument('--boost-include',default='')
a=p.parse_args();root=a.source.resolve();build=a.build_dir.resolve();build.mkdir(parents=True,exist_ok=True)
def body(text,signature):
 start=text.index(signature);end=text.index('\n  }',start)+len('\n  }');return text[start:end]
nv=(root/'src/nvhttp.cpp').read_text()
# The admission the Rust execute takes first, through rust_process_platform_t::enter_start
execute_entry=r'''
  int proc_t::execute(int app_id,std::shared_ptr<rtsp_stream::launch_session_t> launch_session,bool config_read_gate_held){
    host_stream_control::start_guard_t admission {host_stream_control::request_ticket()};
    if (!admission) return 503;
'''
rtsp=(root/'src/rtsp.cpp').read_text()
rtsp_start=rtsp.index('    template<class Function>\n    void run_startup(')
rtsp_end=rtsp.index('\n    }',rtsp_start)+len('\n    }')
rtsp_method=rtsp[rtsp_start:rtsp_end]
terminal=body(nv,'  void terminate_all_streams_from_host(')
support=r'''
#include "src/host_stream_control.h"
#include <nlohmann/json.hpp>
#include <atomic>
#include <chrono>
#include <future>
#include <functional>
#include <iostream>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <sstream>
#include <string>
#include <string_view>
#include <thread>
#include <vector>
using namespace std::string_view_literals;
using namespace std::chrono_literals;
#define BOOST_LOG(level) std::cerr
struct Response {bool ok=false;int status=0;};
struct Request {std::stringstream content;bool authenticated=true;std::map<std::string,std::string> parse_query_string(){return {};}};
using resp_https_t=std::shared_ptr<Response>;using req_https_t=std::shared_ptr<Request>;
std::function<void()> authentication, lifecycle_request, execute_endpoint, physical_endpoint, response_endpoint;
bool validateContentType(resp_https_t,req_https_t,const char*){return true;}
bool authenticate(resp_https_t r,req_https_t q){if(authentication)authentication();if(!q->authenticated)r->status=401;return q->authenticated;}
void print_req(req_https_t){}
void bad_request(resp_https_t r,req_https_t,const char*){r->status=400;}
void service_unavailable(resp_https_t r,const char*){r->status=503;}
void send_response(resp_https_t r,const nlohmann::json&){if(response_endpoint)response_endpoint();r->ok=true;r->status=200;}
namespace crypto {enum class PERM{_all};struct named_cert_t{std::string name,uuid;PERM perm;};}
namespace http {const std::string unique_id="host";}
namespace rtsp_stream {struct launch_session_t{};void terminate_sessions(bool){}}
namespace remote_session {void notify_monitor_shutdown(){}}
namespace stream::session {struct cleanup_reservation_t{~cleanup_reservation_t(){}};struct shared_runtime_finalize_context_t{bool force_display_revert_when_idle=false;};bool finalize_shared_runtime_if_idle(const char*,const shared_runtime_finalize_context_t&){return true;}bool has_shared_runtime_owner(){return false;}}
bool rust_topology_is_shutdown_complete(){return true;}
std::mutex lifecycle;
std::atomic<int> physical_calls{0},launch_sessions{0};
namespace proc {
 struct ctx_t {std::string uuid="app",name="Application";bool remote_monitor_profile=false;bool unsupported_playnite_entry=false;};
 struct proc_t {
  std::vector<ctx_t> apps{ctx_t{}};std::atomic<int> app_id{-1},executions{0};
  const auto &get_apps(){return apps;}
  std::optional<ctx_t> resolve_app(int) const {return apps.empty()?std::nullopt:std::make_optional(apps.front());}
  int running(){return app_id.load();}
  void terminate(){host_stream_control::activity_guard_t guard;if(guard)app_id=-1;}
  int execute(const ctx_t &app,std::shared_ptr<rtsp_stream::launch_session_t> launch_session,bool config_read_gate_held=false);
  int execute(int app_id,std::shared_ptr<rtsp_stream::launch_session_t> launch_session,bool config_read_gate_held=false);
 } proc;
'''
entry_tail=r'''
    (void)app; (void)launch_session; (void)config_read_gate_held;
    if(execute_endpoint)execute_endpoint();
    ++executions;app_id=1;return 0;
  }
}
 struct rust_display_cleanup_t{bool virtual_displays_removed=true,physical_display_recovered=true;};
 rust_display_cleanup_t rust_display_terminate_all(const char*){++physical_calls;if(physical_endpoint)physical_endpoint();return {};}
 void rust_process_terminate_app(bool){proc::proc.terminate();}
 std::mutex exclusive;
 void rust_nvhttp_run_exclusive(void *context,void(*run)(void*)){std::lock_guard lock{exclusive};run(context);}
namespace nvhttp {
 std::mutex &stream_lifecycle_mutex(){if(lifecycle_request)lifecycle_request();return lifecycle;}
 [[maybe_unused]] std::shared_ptr<rtsp_stream::launch_session_t> make_launch_session(bool,bool,const std::map<std::string,std::string>&,const crypto::named_cert_t*){++launch_sessions;return std::make_shared<rtsp_stream::launch_session_t>();}
'''
entry_tail=entry_tail.replace('(void)app;','(void)app_id;').replace('++executions;app_id=1;','++executions;this->app_id=1;')
common=r'''
}
int failures=0;
void check(bool ok,const char *label){std::cout<<(ok?"PASS ":"FAIL ")<<label<<'\n';if(!ok)++failures;}
bool odd(){auto deadline=std::chrono::steady_clock::now()+2s;while(std::chrono::steady_clock::now()<deadline){if(host_stream_control::request_ticket()&1)return true;std::this_thread::yield();}return false;}
bool counted(){std::lock_guard lock{host_stream_control::state().mutex};return host_stream_control::state().active>0;}
struct Gate {std::promise<void> arrived,release;std::shared_future<void> go=release.get_future();std::future<void> entered=arrived.get_future();void block(){arrived.set_value();go.wait();}bool wait(){return entered.wait_for(2s)==std::future_status::ready;}void open(){release.set_value();}};
std::shared_ptr<rtsp_stream::launch_session_t> session(){return std::make_shared<rtsp_stream::launch_session_t>();}
'''
call='proc::proc.execute(1,session())'
process_checks=r'''
void process_during(){
 Gate physical;physical_endpoint=[&]{physical.block();};
 int nested=0;auto terminal=std::async(std::launch::async,[&]{nvhttp::terminate_all_streams_from_host([&]{return true;});});
 check(physical.wait(),"actual terminal reaches final physical endpoint");
 std::unique_lock lock{lifecycle};
 check(CALL==503,"actual execute entry rejects external startup while lifecycle is held during terminal");lock.unlock();
 physical.open();terminal.get();physical_endpoint={};
 host_stream_control::terminate([]{return true;},[&]{nested=CALL;});
 check(nested==503,"actual execute entry rejects startup from terminal-owned cleanup");
 const int before=proc::proc.executions;
 check(CALL==0&&proc::proc.executions==before+1,"actual execute entry permits legitimate new launch after terminal returns");
}
void process_admitted(){
 Gate entered;execute_endpoint=[&]{entered.block();};
 auto launch=std::async(std::launch::async,[]{return CALL;});
 check(entered.wait(),"actual execute entry admits operation before startup endpoint");
 auto terminal=std::async(std::launch::async,[]{nvhttp::terminate_all_streams_from_host([]{return true;});});
 check(odd(),"terminal closes admission while admitted execute endpoint is paused");
 check(counted()&&physical_calls==0&&terminal.wait_for(50ms)==std::future_status::timeout,"execute owner prevents physical recovery through paused startup tail");
 entered.open();check(launch.get()==0,"already-admitted execute may finish");terminal.get();execute_endpoint={};
 check(proc::proc.app_id==-1&&physical_calls==1,"terminal removes application after admitted execute drains");
}
'''.replace('CALL',call)
translation=support+execute_entry+entry_tail+terminal+common
rtsp_support=r'''
#include <optional>
#include <array>
struct Queue {std::vector<std::function<void()>>tasks;template<class T>void push(T t){tasks.emplace_back(std::move(t));}void run(){auto ready=std::move(tasks);tasks.clear();for(auto&t:ready)t();}};
struct RtspAdapter {
 Queue startup_pool;host_stream_control::startup_dispatch_t startup_tasks;std::atomic_bool stopping{false};int finalizers=0;
 void finish_startup(){std::unique_lock lock{lifecycle};++finalizers;}
 void finish_startup(std::optional<std::array<std::uint8_t,16>>){finish_startup();}
'''
rtsp_checks=r'''
};
void pending_start_wait(){
 RtspAdapter server;Gate entered;std::unique_lock lock{lifecycle};int result=-1;
 server.run_startup([&](bool admitted){if(admitted){entered.arrived.set_value();std::unique_lock pending_lock{lifecycle};result=CALL;}});
 auto worker=std::async(std::launch::async,[&]{server.startup_pool.run();});
 check(entered.wait(),"actual RTSP pending worker admitted before waiting for lifecycle");
 auto terminal=std::async(std::launch::async,[]{nvhttp::terminate_all_streams_from_host([]{return true;});});
 check(odd(),"terminal closes admission while actual RTSP worker awaits lifecycle");
 check(counted()&&physical_calls==0&&terminal.wait_for(50ms)==std::future_status::timeout,"terminal drain does not take lifecycle from counted pending start");
 lock.unlock();worker.get();terminal.get();
 check(result==503&&server.finalizers==1&&physical_calls==1,"pending worker cancels execute and finalizes before terminal recovery without inversion");
}
'''.replace('CALL',call)
translation+=rtsp_support+rtsp_method+rtsp_checks
translation+=process_checks+r'''
int main(int argc,char**argv){if(argc!=2)return 2;std::string name=argv[1];
 if(name=="process-during")process_during();else if(name=="process-admitted")process_admitted();else if(name=="pending-start-wait")pending_start_wait();
'''
translation+=' else { return 2; }\n return failures?1:0;\n}\n'
cpp=build/'production-app-start-composition.cpp';cpp.write_text(translation)
exe=build/'production-app-start-composition'
cmd=[a.compiler,'-std=c++23','-Wall','-Wextra','-Werror','-pthread','-I',str(root)]
for include in (a.json_include+';'+a.boost_include).split(';'):
 if include:cmd+=['-I',str(Path(include).resolve())]
subprocess.run(cmd+[str(cpp),'-o',str(exe)],check=True)
cases=['process-during','process-admitted','pending-start-wait']
failed=[]
for case in cases:
 print('CASE',case,flush=True)
 try:
  result=subprocess.run([str(exe),case],timeout=12)
  if result.returncode:failed.append(case)
 except subprocess.TimeoutExpired:failed.append(case+': timeout')
if failed:raise SystemExit('Failed cases: '+', '.join(failed))
