"""Exercise the production web target without Node or host SDKs."""
import argparse
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tempfile
import time


def run(command, *, env=None, success=True, contains=None):
    result = subprocess.run(command, env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    if (result.returncode == 0) != success:
        raise AssertionError(f"Command returned {result.returncode}: {command}\n{result.stdout}")
    if contains and contains not in result.stdout:
        raise AssertionError(f"Expected {contains!r}:\n{result.stdout}")
    return result.stdout


def change_dependency(path, output):
    path.write_text(path.read_text() + "// changed\n")
    # A fixed delay can stay within the same two-second filesystem timestamp
    # bucket. Observe a strictly newer dependency instead, without setting a
    # future mtime that could make the subsequent no-op builds rerun npm.
    deadline = time.monotonic() + 10
    while path.stat().st_mtime_ns <= output.stat().st_mtime_ns:
        if time.monotonic() >= deadline:
            raise AssertionError(f"Dependency mtime did not advance beyond the output: {path}")
        time.sleep(0.05)
        path.touch()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repository", type=Path, default=Path(__file__).resolve().parents[2])
    parser.add_argument("--cmake", default="cmake")
    parser.add_argument("--generator", choices=("Unix Makefiles", "Ninja"))
    parser.add_argument("--make-program")
    args = parser.parse_args()
    if args.generator:
        test(args, args.generator, args.make_program)
    else:
        # The make of macOS compares whole seconds
        if sys.platform != "darwin":
            test(args, "Unix Makefiles", shutil.which("make"))
        test(args, "Ninja", shutil.which("ninja"))


def test(args, generator, make_program):
    repository = args.repository.resolve()

    # Spaces also exercise quoting of the output directory passed through -E env.
    with tempfile.TemporaryDirectory(prefix="web build ") as directory:
        fixture = Path(directory)
        source = fixture / "source"
        build = fixture / "build"
        log = fixture / "npm.jsonl"
        fail = fixture / "fail"
        env = dict(os.environ, WEB_TEST_LOG=str(log), WEB_TEST_FAIL=str(fail))
        app = source / "assets/common/assets/web"
        (app / "src").mkdir(parents=True)
        (app / "package-lock.json").write_text("{}\n")
        (app / "src/page.js").write_text("// source fixture\n")
        # Generated files must remain excluded even if present at configure time.
        generated_files = [app / generated / "generated.js"
                           for generated in ("node_modules", "dist", ".vite", ".cache", "coverage")]
        for file in generated_files:
            file.parent.mkdir()
            file.write_text("// generated fixture\n")

        npm_script = fixture / "fake_npm.py"
        npm_script.write_text('''import json
import os
from pathlib import Path
import shutil
import sys

with open(os.environ["WEB_TEST_LOG"], "a") as log:
    log.write(json.dumps(sys.argv[1:]) + "\\n")
if sys.argv[1:] == ["run", "build"]:
    # Vite empties the output first
    output = Path(os.environ["SUNSHINE_WEB_OUTPUT_DIR"])
    shutil.rmtree(output, ignore_errors=True)
    if Path(os.environ["WEB_TEST_FAIL"]).exists():
        sys.exit("injected build failure")
    output.mkdir(parents=True)
    (output / "index.html").write_text("entrypoint\\n")
''')
        npm = fixture / "npm"
        npm.write_text(f"#!/bin/sh\nexec {shlex.quote(sys.executable)} {shlex.quote(str(npm_script))} \"$@\"\n")
        npm.chmod(0o755)

        (source / "CMakeLists.txt").write_text(f'''cmake_minimum_required(VERSION 3.20)
project(WebBuildFixture VERSION 1.0.0 LANGUAGES NONE)
set(SUNSHINE_SOURCE_ASSETS_DIR "${{CMAKE_SOURCE_DIR}}/assets")
include("{repository.as_posix()}/cmake/targets/web.cmake")
# Match sunshine's target-level dependency and verify it orders native consumers.
add_custom_target(native_consumer ALL
    COMMAND "${{CMAKE_COMMAND}}" -E cat "${{SUNSHINE_WEB_OUTPUT_DIR}}/index.html"
    VERBATIM)
add_dependencies(native_consumer web_ui)
''')
        run([args.cmake, "-S", str(source), "-B", str(build), "-G", generator,
             f"-DCMAKE_MAKE_PROGRAM={make_program}", f"-DSUNSHINE_NPM_EXECUTABLE={npm}"], env=env)
        index = build / "web_ui/index.html"
        cycles = 0

        def calls():
            return [json.loads(line) for line in log.read_text().splitlines()]

        def build_web(*, success=True):
            nonlocal cycles
            command = [args.cmake, "--build", str(build), "--parallel", "8"]
            run(command, env=env, success=success, contains=None if success else "injected build failure")
            cycles += 1
            expected = [["ci", "--ignore-scripts", "--no-audit", "--no-fund", "--prefer-offline"], ["run", "build"]]
            assert calls() == expected * cycles, calls()
            if success:
                assert index.read_text() == "entrypoint\n"
                run(command, env=env)
                assert calls() == expected * cycles, "An unchanged build reran npm"

        build_web()
        index.unlink()
        build_web()
        change_dependency(app / "src/page.js", index)
        for file in generated_files:
            file.write_text("// updated generated file\n")
        build_web()

        # A failed build must not publish success or reuse old output.
        change_dependency(app / "package-lock.json", index)
        fail.touch()
        build_web(success=False)
        assert not index.exists()
        fail.unlink()
        build_web()

        run([args.cmake, "--build", str(build), "--target", "clean"], env=env)
        assert not index.exists()
        build_web()
        print(f"PASS: {generator}: parallel build, incremental no-ops, output/source recovery, "
              "ignored generated files, failure/retry and clean")


if __name__ == "__main__":
    main()
