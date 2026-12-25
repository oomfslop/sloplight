var result={windows:[],focused:false};
var active=workspace.activeWindow;
result.foreground_pid=active && active.normalWindow && !active.minimized ? Number(active.pid) : 0;
var windows=workspace.windowList();
// Prefer a fullscreen game over its launcher/dialog, without matching titles.
windows.sort(function(a,b) { return Number(b.fullScreen)-Number(a.fullScreen); });
for (var i=0;i<windows.length;i++) {
  var w=windows[i];
  if (pids.indexOf(w.pid)<0 || !w.normalWindow || w.skipTaskbar || !w.internalId) continue;
  var identity=String(w.pid)+":"+String(w.internalId);
  result.windows.push(identity);
  if (activate.indexOf(identity)<0 || result.focused) continue;
  w.minimized=false;
  workspace.activeWindow=w;
  result.focused=workspace.activeWindow===w;
}
callDBus(destination,'/Focus','dev.vibeshine.Focus','Result',JSON.stringify(result));
