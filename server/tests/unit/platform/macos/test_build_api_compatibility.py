"""Compile the macOS working-directory initializer against real Boost.

This is a portable API regression test, not a native macOS build.
Pass the configured Boost include directories with --include-dir (semicolon
lists are accepted).
"""

import argparse
from pathlib import Path
import re
import subprocess
import tempfile


def function(source, marker):
    begin = source.index(marker)
    end = source.index('{', begin) + 1
    depth = 1
    while depth:
        depth += (source[end] == '{') - (source[end] == '}')
        end += 1
    return source[begin:end]


def check_process(root, compiler, includes, process_library, directory):
    source = (root / 'src/platform/macos/misc.mm').read_text()
    production = function(source, 'bp::child run_command(')
    cpp = directory / 'command.cpp'
    cpp.write_text('''
#include <boost/program_options/parsers.hpp>
#include "src/boost_process_shim.h"
namespace bp = boost_process_shim;
namespace v2 = boost::process::v2;
''' + production)
    # Check every production launch branch, including grouped/ungrouped launches
    # and an empty working directory, with the actual process and shim types.
    subprocess.run([compiler, '-std=c++23', '-fsyntax-only', '-I', str(root),
                    *includes, str(cpp)], check=True)

    initializers = re.findall(r'auto start = [^;]+;', production)
    assert len(initializers) == 2, 'Expected grouped and ungrouped cwd initializers'
    cases = '\n'.join('''
void case_INDEX(const std::string &directory) {
  v2::filesystem::path working_dir(directory);
  INITIALIZER
  // The temporary path/string and later mutation must not invalidate the cwd.
  working_dir.clear();
  v2::posix::default_launcher launcher;
  const auto error = start.on_exec_setup(launcher, {}, nullptr);
  if (directory.empty() || !std::filesystem::exists(directory)) {
    assert(error);
  } else {
    assert(!error);
    assert(std::filesystem::equivalent(std::filesystem::current_path(), directory));
  }
}
'''.replace('INDEX', str(index)).replace('INITIALIZER', initializer)
                      for index, initializer in enumerate(initializers))
    cpp.write_text('''
#include <boost/process/v2/start_dir.hpp>
#include <boost/version.hpp>
#include <cassert>
#include <filesystem>
#include <iostream>
#include <string>
namespace v2 = boost::process::v2;
''' + cases + '''
int main(int argc, char **argv) {
  assert(argc == 2);
  const std::string valid = argv[1];
  case_0(valid);
  case_1(valid);
  case_0(valid + "/missing");
  case_1(valid + "/missing");
  std::cout << "Both cwd initializers passed with Boost " << BOOST_LIB_VERSION << '\\n';
}
''')
    binary = directory / 'command'
    library_flags = ['-lboost_process']
    if process_library:
        library_flags = [str(process_library), '-Wl,-rpath,' + str(process_library.parent)]
    subprocess.run([compiler, '-std=c++23', '-pthread', *includes, str(cpp),
                    *library_flags, '-o', str(binary)], check=True)
    working_dir = directory / 'working directory with spaces'
    working_dir.mkdir()
    subprocess.run([str(binary), str(working_dir)], check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--repo', type=Path, default=Path(__file__).resolve().parents[4])
    parser.add_argument('--compiler', default='c++')
    parser.add_argument('--include-dir', action='append', default=[])
    parser.add_argument('--process-library', type=Path)
    args = parser.parse_args()
    includes = ['-I' + path for item in args.include_dir for path in item.split(';') if path]
    with tempfile.TemporaryDirectory(prefix='macos-api-') as temporary:
        directory = Path(temporary)
        check_process(args.repo, args.compiler, includes, args.process_library, directory)


if __name__ == '__main__':
    main()
