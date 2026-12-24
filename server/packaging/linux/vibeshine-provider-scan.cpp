/**
 * Unprivileged Steam/Lutris catalog scanner.
 *
 * This program is only executed by the session broker after it has entered
 * the controller-selected desktop user's identity and environment.
 */
#include "desktop-helpers.h"

int main(int argc, char **argv) {
  return rust_provider_scan(argc, argv);
}
