#!/usr/bin/env python3
"""Boot sap on the DongshanPi One over its serial port, and print its console until the
kernel halts. Build first with build.sh.

    run.py [--seconds <n>] [--log <file>] [<kernel image>]

The board must be at its U-Boot prompt: the port at 115200, and Enter held while the board
gets power. Everything goes into RAM; nothing is ever written to the board's flash or saved
in U-Boot's environment.

U-Boot can't load files over this port, so it is made to write a small program into RAM
(receiver.rs), which receives the rest.

The kernel restarts the board when a run is over, as dongshanpi.dts has it. If it hangs, the
board's watchdog does: after --seconds (60 by default, 350 at most), or once the time is over
that a program has asked the watchdog's driver for (user/programs/watchdog), as check does.
This script holds Enter all the while, so the board is at U-Boot's prompt again, for the next
run.

With the board's Ethernet port connected to this computer, check tries that as well, if this
end has the address 10.77.0.1/24; the board takes 10.77.0.2.

SERIAL is the port, /dev/ttyACM0 by default. Exits with 0 if the kernel says that the run
was a success.
"""
import argparse, fcntl, os, select, struct, sys, termios, time, zlib

ROOT = os.path.realpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../.."))
OUT = f"{ROOT}/target/board/dongshanpi"
PROMPT = b"SigmaStar # "

# Where things go in RAM. The kernel has to be at a multiple of 2 MiB.
KERNEL = 0x20200000
RECEIVER = 0x26000000
DEVICE_TREE = 0x25000000

FAST = 1_200_000  # receiver.rs: FAST_DIVISOR
BLOCK = 16 << 10
WATCHDOG_HZ = 12_000_000


class Port:
    def __init__(self, path):
        self.file = os.open(path, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
        fcntl.ioctl(self.file, termios.TIOCEXCL)
        self.set_speed(115200)

    def set_speed(self, speed):
        """Any speed, raw: the kernel's struct termios2 with BOTHER, as Python has none."""
        flags = termios.CS8 | termios.CREAD | termios.CLOCAL | 0o010000
        settings = struct.pack("4I20x2I", 0, 0, flags, 0, speed, speed)
        TCSETSW2 = 0x402C542C
        fcntl.ioctl(self.file, TCSETSW2, settings)

    def read(self, seconds):
        ready = select.select([self.file], [], [], seconds)[0]
        return os.read(self.file, 65536) if ready else b""

    def write(self, data):
        data = memoryview(data)
        while data:
            select.select([], [self.file], [])
            data = data[os.write(self.file, data[:4096]):]

    def until(self, end, seconds):
        """What comes until `end` did, or for so many seconds."""
        got, stop = b"", time.time() + seconds
        while end not in got and time.time() < stop:
            got += self.read(0.05)
        return got


def image_of(path):
    """What an ELF file has in memory, from its lowest physical address on."""
    data = open(path, "rb").read()
    offset, count = struct.unpack_from("<I", data, 28)[0], struct.unpack_from("<H", data, 44)[0]
    segments = [struct.unpack_from("<8I", data, offset + 32 * i) for i in range(count)]
    # Type, offset, virtual and physical address, size in the file.
    loaded = [(s[3], data[s[1]:s[1] + s[4]]) for s in segments if s[0] == 1 and s[4]]
    start = min(address for address, _ in loaded)
    image = bytearray(max(address + len(part) for address, part in loaded) - start)
    for address, part in loaded:
        image[address - start:address - start + len(part)] = part
    return bytes(image)


def command(port, line):
    port.write(line.encode() + b"\r")
    got = port.until(PROMPT, 5)
    if PROMPT not in got:
        sys.exit(f"run.py: no answer from U-Boot to {line!r}: {got!r}")
    return got


def start_receiver(port):
    # It may still wait there, if this script was stopped while it sent something.
    port.set_speed(FAST)
    port.write(put(DEVICE_TREE, b""))
    if port.until(b"K", 0.2).endswith(b"K"):
        return
    port.set_speed(115200)

    port.read(0.1)
    port.write(b"\r")
    if PROMPT not in port.until(PROMPT, 2):
        sys.exit("run.py: the board isn't at U-Boot's prompt; hold Enter while it gets power")
    port.read(0.1)

    program = image_of(f"{OUT}/receiver")
    program += bytes(-len(program) % 4)
    for i, (word,) in enumerate(struct.iter_unpack("<I", program)):
        command(port, f"mw.l {RECEIVER + 4 * i:x} {word:x}")
    said = command(port, f"crc32 {RECEIVER:x} {len(program):x}").decode("utf8", "replace")
    if f"{zlib.crc32(program):08x}" not in said:
        sys.exit(f"run.py: the receiver didn't arrive whole: {said}")

    port.write(f"go {RECEIVER:x}\r".encode())
    if b"ready\n" not in port.until(b"ready\n", 3):
        sys.exit("run.py: the receiver doesn't start")
    port.set_speed(FAST)
    time.sleep(0.05)


def put(address, data):
    """The request to put `data` there."""
    return b"W" + struct.pack("<3I", address, len(data), zlib.crc32(data)) + data


def request(port, message):
    for _ in range(10):
        port.write(message)
        answer = port.until(b"K", 3)
        if answer.endswith(b"K"):
            return
        print(f"run.py: sending again ({answer!r})", file=sys.stderr)
    sys.exit("run.py: the board doesn't receive")


def send(port, address, data):
    for i in range(0, len(data), BLOCK):
        request(port, put(address + i, data[i:i + BLOCK]))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--seconds", type=int, default=60)
    parser.add_argument("--log", default=f"{OUT}/console.log")
    parser.add_argument("image", nargs="?", default=f"{OUT}/sap-kernel")
    asked = parser.parse_args()
    if not 1 <= asked.seconds <= 350:
        sys.exit("run.py: from 1 to 350 seconds")

    image = image_of(asked.image)
    if KERNEL + len(image) > DEVICE_TREE:
        sys.exit("run.py: the image is too large")
    port = Port(os.environ.get("SERIAL", "/dev/ttyACM0"))
    start_receiver(port)
    began = time.time()
    send(port, KERNEL, image)
    send(port, DEVICE_TREE, open(f"{OUT}/dongshanpi.dtb", "rb").read())
    print(f"run.py: sent {len(image) >> 10} KiB in {time.time() - began:.1f} s", file=sys.stderr)

    numbers = struct.pack("<3I", KERNEL, DEVICE_TREE, asked.seconds * WATCHDOG_HZ)
    request(port, b"G" + numbers + struct.pack("<I", zlib.crc32(numbers)))
    port.set_speed(115200)

    # The console, until U-Boot is back. Enter has to come all the time, as U-Boot looks for
    # it only for a moment; sap doesn't read the port.
    said, last = b"", time.time()
    with open(asked.log, "wb") as log:
        while PROMPT not in said[-200:]:
            if time.time() > last + asked.seconds + 20:
                sys.exit("run.py: the board didn't come back; it may need its power cycled")
            port.write(b"\r")
            new = port.read(0.004)
            if new:
                last = time.time()
            said += new
            log.write(new)
            log.flush()
            sys.stdout.write(new.decode("utf8", "replace").replace("\r", ""))
            sys.stdout.flush()
    print()
    sys.exit(0 if b"halted by user (success)" in said else 1)


main()
