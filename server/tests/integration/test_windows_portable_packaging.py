"""Pack a portable ZIP from tiny PE fixtures, without a Windows SDK."""
import argparse
import os
import shutil
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts"))
from package_portable import create_portable


def run(command):
    subprocess.run(command, check=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--clang", default="clang")
    parser.add_argument("--link", default="lld-link")
    parser.add_argument("--architecture", choices=("AMD64", "ARM64"))
    args = parser.parse_args()
    for architecture in [args.architecture] if args.architecture else ["AMD64", "ARM64"]:
        test(args, architecture)


def test(args, architecture):
    target, machine, machine_id = {
        "AMD64": ("x86_64-pc-windows-msvc", "x64", 0x8664),
        "ARM64": ("aarch64-pc-windows-msvc", "arm64", 0xaa64),
    }[architecture]
    with tempfile.TemporaryDirectory(prefix="portable package ") as temp:
        fixture = Path(temp)
        payload = fixture / "payload"
        payload.mkdir()

        # No SDK/system imports. Model /MD TrueHDR and a transitive VC CRT import.
        redist = fixture / "compiler redist"
        redist.mkdir()
        for name in ("vcruntime140_1", "vcruntime140", "vibeshine_truehdr", "nvngx_truehdr"):
            source = fixture / f"{name}.c"
            dependency = "vcruntime140_1" if name == "vcruntime140" else "vcruntime140" if name == "vibeshine_truehdr" else None
            extra_import = f"__declspec(dllimport) int {dependency}_fixture(void);\n" if dependency else ""
            value = f"{dependency}_fixture()" if dependency else "0"
            source.write_text(extra_import + f"__declspec(dllexport) int {name}_fixture(void) {{ return {value}; }}\n")
            obj = fixture / f"{name}.obj"
            run([args.clang, f"--target={target}", "-c", str(source), "-o", str(obj)])
            library = fixture / f"{name}.lib"
            run([args.link, "/dll", "/noentry", "/nodefaultlib", f"/machine:{machine}",
                 f"/out:{payload / (name + '.dll')}", f"/implib:{library}", str(obj),
                 *([str(fixture / (dependency + ".lib"))] if dependency else [])])
        for name in ("vcruntime140", "vcruntime140_1"):
            shutil.move(payload / (name + ".dll"), redist / (name + ".dll"))
        source = fixture / "host.c"
        source.write_text("""volatile int zero_filled_fixture[256];
int main(void) { return zero_filled_fixture[0]; }
""")
        obj = fixture / "host.obj"
        run([args.clang, f"--target={target}", "-c", str(source), "-o", str(obj)])
        run([args.link, "/entry:main", "/subsystem:console", "/nodefaultlib", f"/machine:{machine}",
             f"/out:{payload / 'sunshine.exe'}", str(obj)])
        tools = payload / "tools"
        tools.mkdir()
        shutil.copyfile(payload / "sunshine.exe", tools / "dxgi-info.exe")

        def package(failure=None, redistributables=(redist,)):
            stage = fixture / "Vibeshine-portable"
            shutil.rmtree(stage, ignore_errors=True)
            shutil.copytree(payload, stage)
            try:
                archive = create_portable(stage, machine_id, redistributables)
            except SystemExit as error:
                if failure and failure in str(error):
                    return
                raise AssertionError(f"Expected {failure!r}, got {error}")
            assert not failure, f"Expected {failure!r}"
            with zipfile.ZipFile(archive) as zipped:
                names = {name.removeprefix("Vibeshine-portable/") for name in zipped.namelist()}
                assert {"sunshine.exe", "tools/dxgi-info.exe", "vcruntime140.dll", "vcruntime140_1.dll",
                        "vibeshine_truehdr.dll", "nvngx_truehdr.dll", "start-portable.cmd", "README-portable.txt",
                        "config/sunshine.conf"} <= names
                assert "nvcuda.dll" not in names
                config = zipped.read("Vibeshine-portable/config/sunshine.conf").decode()
                assert dict(line.split(" = ", 1) for line in config.splitlines() if " = " in line) == {
                    "virtual_display_mode": "disabled", "dd_configuration_option": "disabled",
                    "install_steam_audio_drivers": "false"}
                assert b"\r\n" in zipped.read("Vibeshine-portable/start-portable.cmd")

        def link_importer(output, dependency, entry):
            """A program or DLL that needs `dependency`.dll"""
            source = fixture / "importer.c"
            obj = fixture / "importer.obj"
            source.write_text(f"__declspec(dllexport) int {dependency}_fixture(void) {{ return 0; }}\n")
            run([args.clang, f"--target={target}", "-c", str(source), "-o", str(obj)])
            library = fixture / f"{dependency}.lib"
            run([args.link, "/dll", "/noentry", "/nodefaultlib", f"/machine:{machine}",
                 f"/out:{fixture / (dependency + '.dll')}", f"/implib:{library}", str(obj)])
            source.write_text(f"__declspec(dllimport) int {dependency}_fixture(void);\n"
                              f"__declspec(dllexport) int main(void) {{ return {dependency}_fixture(); }}\n")
            run([args.clang, f"--target={target}", "-c", str(source), "-o", str(obj)])
            run([args.link, *entry, "/nodefaultlib", f"/machine:{machine}", f"/out:{output}", str(obj), str(library)])

        package()

        truehdr = payload / "nvngx_truehdr.dll"
        host = payload / "sunshine.exe"
        dll, program = ["/dll", "/noentry"], ["/entry:main", "/subsystem:console"]
        for image, dependency, entry, failure in (
            # The NVIDIA driver has it, and only RTX HDR loads the importer
            (truehdr, "nvcuda", dll, None),
            (truehdr, "missing", dll, "needs missing.dll"),
            (host, "nvcuda", program, "would not start without an NVIDIA GPU"),
            (host, "vcruntime140d", program, "is a debug build"),
        ):
            backup = image.read_bytes()
            link_importer(image, dependency, entry)
            package(failure)
            image.write_bytes(backup)

        # A developer's Windows folder must not supply the compiler runtimes
        os.environ["SystemRoot"] = str(redist)
        package("needs vcruntime140.dll")
        del os.environ["SystemRoot"]

        original = host.read_bytes()
        header = int.from_bytes(original[0x3c:0x40], "little")
        section = header + 24 + int.from_bytes(original[header + 20:header + 22], "little")
        for offset, value, failure in (
            (0, b"NO", "is not a valid program"),
            (header, b"NOPE", "is not a valid program"),
            (header + 4, b"\x4c\x01", "is for another architecture"),
            (section + 20, len(original).to_bytes(4, "little"), "is not a valid program"),
        ):
            invalid = bytearray(original)
            invalid[offset:offset + len(value)] = value
            host.write_bytes(invalid)
            package(failure)
        host.write_bytes(original)

        (payload / "config").mkdir()
        (payload / "config/private-key").write_text("must not ship")
        package("must not be in the package")


if __name__ == "__main__":
    main()
