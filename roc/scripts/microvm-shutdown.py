#!/usr/bin/env python3
"""Exercise the public guest shutdown API and process exit on native or actual Hermit."""
import argparse
import os
import selectors
import subprocess
import time


def run(binary, loader, mode):
    env = os.environ.copy()
    env["SHUTDOWN_TEST_MODE"] = mode
    command = [binary]
    if loader:
        command = ["qemu-system-x86_64"]
        if os.access("/dev/kvm", os.R_OK | os.W_OK):
            command += ["-enable-kvm"]
        command += [
            "-cpu", "qemu64,apic,fsgsbase,fxsr,rdrand,rdseed,rdtscp,xsave,xsaveopt",
            "-smp", "1", "-m", "128M", "-display", "none", "-serial", "stdio",
            "-device", "isa-debug-exit,iobase=0xf4,iosize=0x04",
            "-kernel", loader, "-initrd", binary,
            "-append", f"env=SHUTDOWN_TEST_MODE={mode}",
        ]
    process = subprocess.Popen(command, env=env, stdin=subprocess.PIPE,
                               stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    output = bytearray()
    selector = selectors.DefaultSelector()
    try:
        selector.register(process.stdout, selectors.EVENT_READ)
        until = time.monotonic() + 60
        while b"shutdown-fixture: request in flight" not in output:
            if time.monotonic() >= until:
                raise AssertionError("fixture did not start")
            if not selector.select(timeout=0.1):
                continue
            chunk = os.read(process.stdout.fileno(), 4096)
            if not chunk:
                raise AssertionError("fixture exited before a request was in flight")
            output.extend(chunk)
        # A near miss must not begin shutdown. The same reader consumes the exact line next.
        process.stdin.write(b"punk-microvm: shutdown now\n")
        process.stdin.flush()
        time.sleep(0.1)
        assert process.poll() is None, "near-match shutdown line stopped the guest"
        start = time.monotonic()
        process.stdin.write(b"punk-microvm: shutdown\n")
        process.stdin.flush()
        # Keep serial stdin open: an EOF is not the shutdown request.
        until = start + 13
        while process.poll() is None:
            if time.monotonic() >= until:
                raise AssertionError("guest exceeded drain + callback shutdown bound")
            if selector.select(timeout=0.05):
                output.extend(os.read(process.stdout.fileno(), 4096))
        output.extend(process.stdout.read())
        elapsed = time.monotonic() - start
        text = output.decode(errors="replace")
        assert process.returncode == (3 if loader else 0), text
        assert "panicked" not in text, text
        if mode in ("request-hang", "both-hang"):
            assert "request completed" not in text, text
            assert "drain deadline reached" in text, text
            assert "flush started" in text, text
            if mode == "both-hang":
                assert "flush completed" not in text, text
                assert 9.5 <= elapsed < 12, elapsed
            else:
                assert "flush completed" in text, text
                assert 7.5 <= elapsed < 11, elapsed
        else:
            assert "request completed" in text, text
            if mode != "wrapper":
                assert text.index("request completed") < text.index("flush started"), text
            if mode in ("callback-hang", "drop-hang"):
                assert ("flush completed" in text) == (mode == "drop-hang"), text
                assert 1.8 <= elapsed < 4, elapsed
            elif mode == "flush":
                assert text.count("flush completed") == 1, text
                assert elapsed < 2, elapsed
            else:
                assert "flush started" not in text, text
        print(f"microvm shutdown: {'hermit' if loader else 'native'} {mode}: OK ({elapsed:.2f}s)")
    except BaseException:
        print(output.decode(errors="replace"))
        raise
    finally:
        selector.close()
        if process.poll() is None:
            process.kill()
        process.wait(timeout=5)
        process.stdin.close()
        process.stdout.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    parser.add_argument("--loader")
    args = parser.parse_args()
    for test_mode in ("flush", "callback-hang", "drop-hang", "request-hang", "both-hang", "wrapper"):
        run(args.binary, args.loader, test_mode)
