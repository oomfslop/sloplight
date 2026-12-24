"""Execute production focus helpers and KWin script with deterministic OS ports.

The platform effects are stubbed; the helper bodies and KWin selection code are read verbatim from production. This is not a Windows/macOS runtime test.
"""
import argparse
import json
from pathlib import Path
import re
import subprocess
import tempfile


def block(source, marker):
    begin = source.index(marker)
    brace = source.index('{', begin)
    depth = 1
    end = brace + 1
    while depth:
        depth += (source[end] == '{') - (source[end] == '}')
        end += 1
    return source[begin:end]


def linux_rtx_hdr_foreground(root, compiler):
    source = (root / 'packaging/linux/vibeshine-session-broker.c').read_text()
    route = block(source, 'case RTX_HDR_FOREGROUND:')
    harness = r"""
#include <cassert>
#include <cstring>
#include <cstddef>
struct session_identity {};
static int user_calls=0, direct_calls=0;
int execv(const char *, char *const[]) { ++direct_calls; return -1; }
int exec_user_service(const session_identity *identity, const char *directory,
                      char *const args[], bool recover, bool hdr) {
  assert(identity && !directory && !recover && !hdr);
  assert(!std::strcmp(args[0],"/usr/libexec/vibeshine/vibeshine-app-focus"));
  assert(!std::strcmp(args[1],"--foreground"));
  assert(!std::strcmp(args[2],"steam") && !std::strcmp(args[3],"2679460"));
  assert(!args[4]); ++user_calls; return 37;
}
int route(const session_identity *identity, char **argv) {
  constexpr int RTX_HDR_FOREGROUND=1;
  switch (RTX_HDR_FOREGROUND) { PRODUCTION }
  return 126;
}
int main() {
  session_identity identity;
  char a0[]="broker", a1[]="rtx-hdr-foreground", a2[]="steam", a3[]="2679460";
  char *args[]={a0,a1,a2,a3,nullptr};
  assert(route(&identity,args)==37);
  assert(user_calls==1 && direct_calls==0);
}
""".replace('PRODUCTION', route)
    with tempfile.TemporaryDirectory(prefix='rtx-hdr-foreground-route-') as directory:
        directory = Path(directory)
        cpp = directory / 'route.cpp'
        cpp.write_text(harness)
        subprocess.run([compiler, '-std=c++23', str(cpp), '-o', str(directory / 'route')], check=True)
        subprocess.run([str(directory / 'route')], check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--compiler', default='g++')
    parser.add_argument('--node', default='node')
    parser.add_argument('--repo', type=Path, default=Path(__file__).resolve().parents[2])
    args = parser.parse_args()
    root = args.repo.resolve()
    linux_rtx_hdr_foreground(root, args.compiler)
    header = (root / 'packaging/linux/managed_app_focus_kwin.h').read_text()
    script = re.search(r'R"JS\((.*?)\)JS"', header, re.S).group(1)
    script = script[:script.index('callDBus(')]
    js = r'''
const assert=require('assert'),vm=require('vm');
const production=PRODUCTION;
function run(windows,pids,activate,accept=()=>true,initial=null) {
 const workspace={windowList:()=>windows}; let active=initial;
 Object.defineProperty(workspace,'activeWindow',{get:()=>active,set:w=>{if(accept(w))active=w;}});
 const context={workspace,pids,activate};vm.runInNewContext(production,context);
 return {result:JSON.parse(JSON.stringify(context.result)),active};
}
function window(pid,id,extra={}){return {pid,internalId:id,normalWindow:true,skipTaskbar:false,fullScreen:false,minimized:true,...extra};}
let native=window(7,'wayland-game'),xwayland=window(8,'xwayland-game',{fullScreen:true}),splash=window(7,'splash');
let ignored=[window(99,'unrelated'),window(7,'dialog',{normalWindow:false}),window(7,'taskbar',{skipTaskbar:true})];
let scan=run([splash,native,xwayland,...ignored],[7,8],[]);assert.deepStrictEqual(scan.result.windows,['8:xwayland-game','7:splash','7:wayland-game']);assert.strictEqual(scan.active,null);
let apply=run([splash,native,xwayland,...ignored],[7,8],['7:wayland-game']);assert.strictEqual(apply.active,native);assert.strictEqual(native.minimized,false);assert.strictEqual(apply.result.focused,true);
assert.strictEqual(run([native],[7],['7:gone']).active,null);
assert.strictEqual(run([native],[7],['7:wayland-game'],()=>false).result.focused,false);
assert.deepStrictEqual(run([native,xwayland],[8],[]).result.windows,['8:xwayland-game']);
assert.deepStrictEqual(run([native,xwayland],[],[]).result.windows,[]);
assert.deepStrictEqual(run([], [7],[]).result.windows,[]);
let fallback=run([xwayland,native],[7,8],['8:xwayland-game','7:wayland-game'],w=>w===native);assert.strictEqual(fallback.active,native);assert.strictEqual(fallback.result.focused,true);
// Read-only HDR observations must not unminimize or activate any window.
native.minimized=false;
let observe=run([native,xwayland],[1],[],()=>{throw Error('read-only query attempted activation');},native);
assert.strictEqual(observe.result.foreground_pid,7);assert.strictEqual(observe.active,native);
assert.strictEqual(run([native],[1],[],()=>true,{pid:99,normalWindow:false}).result.foreground_pid,0);
assert.strictEqual(run([native],[1],[],()=>true,{pid:7,normalWindow:true,minimized:true}).result.foreground_pid,0);
console.log('production KWin script: passed');
'''.replace('PRODUCTION', json.dumps(script))
    subprocess.run([args.node, '-e', js], check=True)


if __name__ == '__main__':
    main()
