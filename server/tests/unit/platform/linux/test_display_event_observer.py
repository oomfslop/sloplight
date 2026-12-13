"""Execute the Linux display observer's callbacks.

No live compositor, session broker, or display is changed by these fixtures.
"""
import pathlib
import shlex
import subprocess
import sys
import tempfile

root = pathlib.Path(sys.argv[1]).resolve()
generated = pathlib.Path(sys.argv[2]).resolve()
c_compiler, compiler = sys.argv[3:5]


c_program = r'''
#define main observer_program_main
#include "packaging/linux/vibeshine-display-observer.c"
#undef main
#include <assert.h>

int main(void) {
  FILE *capture = tmpfile();
  assert(capture && dup2(fileno(capture), STDOUT_FILENO) >= 0);
  struct observer observer = {.watch = true};
  wl_list_init(&observer.outputs);
  struct observed_output *output = calloc(1, sizeof(*output));
  assert(output);
  output->observer = &observer;
  output->registry_name = 42;
  wl_list_insert(&observer.outputs, &output->link);
  observer.output_count = 1;
  output_geometry(output, NULL, 0, 0, 600, 340, 0, "physical", "monitor", 0);
  output_mode(output, NULL, WL_OUTPUT_MODE_CURRENT, 3840, 2160, 120000);
  output_scale(output, NULL, 1);
  output_name(output, NULL, "HDMI-A-1");
  output_done(output, NULL); // Enumeration is a baseline, not a topology event.
  dpms_supported(output, NULL, 1);
  dpms_mode(output, NULL, 3);
  dpms_done(output, NULL);
  observer.ready = true;
  puts("READY");
  output_mode(output, NULL, WL_OUTPUT_MODE_CURRENT, 3840, 2160, 120000);
  output_mode(output, NULL, 0, 800, 600, 60000); // Non-current modes cannot invent a change.
  output_done(output, NULL);
  output_mode(output, NULL, WL_OUTPUT_MODE_CURRENT, 1920, 1080, 60000);
  output_done(output, NULL);
  output_done(output, NULL); // No repeated topology traffic while idle.
  dpms_mode(output, NULL, 0);
  dpms_done(output, NULL);
  output_name(output, NULL, "invalid name");
  assert(!strcmp(output->name, "HDMI-A-1"));
  registry_remove(&observer, NULL, 42);
  assert(observer.output_count == 0 && wl_list_empty(&observer.outputs));
  fflush(stdout);
  rewind(capture);
  char content[1024] = {0};
  assert(fread(content, 1, sizeof(content) - 1, capture) > 0);
  assert(!strcmp(content, "S\tHDMI-A-1\t1\t3\nREADY\nT\tHDMI-A-1\nS\tHDMI-A-1\t1\t0\nT\tHDMI-A-1\n"));
  fclose(capture);
  return 0;
}
'''

with tempfile.TemporaryDirectory(prefix="linux-display-events-") as temporary:
    temporary = pathlib.Path(temporary)
    c_source, c_binary = temporary / "events.c", temporary / "events"
    c_source.write_text(c_program)
    flags = shlex.split(subprocess.check_output(["pkg-config", "--cflags", "--libs", "wayland-client"], text=True))
    subprocess.run([c_compiler, "-std=gnu11", "-Wall", "-Wextra", "-Werror", "-I", str(root),
                    "-I", str(generated), str(c_source), str(generated / "dpms.c"), *flags,
                    "-o", str(c_binary)], check=True)
    subprocess.run([str(c_binary)], check=True)
