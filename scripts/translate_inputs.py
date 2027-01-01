"""Components made here for the boot `x86-full-translate` (scripts/test-matrix.py): what `translate` on Nacre and the
compiler tool on Linux must make the same bytes of. Each is one core module, not instantiated: the compiler compiles every
function of it all the same. Nothing here is random."""
import struct

COMPONENT = b"\0asm\x0d\0\x01\0"
I32, F32, F64 = 0x7F, 0x7D, 0x7C


def number(n):
    """Unsigned LEB128."""
    out = bytearray()
    while True:
        out.append(n & 0x7F | (0x80 if n > 0x7F else 0))
        n >>= 7
        if not n:
            return bytes(out)


def section(kind, content):
    return bytes([kind]) + number(len(content)) + content


def vector(items):
    return number(len(items)) + b"".join(items)


def component(functions, data=b""):
    """A component of one module with `functions`, each (parameters, result, code without its `end`), and a memory that
    holds `data` from address 0."""
    types = []
    for parameters, result, _ in functions:
        if (parameters, result) not in types:
            types.append((parameters, result))
    module = b"\0asm\x01\0\0\0"
    module += section(1, vector([b"\x60" + vector([bytes([p]) for p in ps]) + vector([bytes([r])]) for ps, r in types]))
    module += section(3, vector([number(types.index((ps, r))) for ps, r, _ in functions]))
    module += section(5, vector([b"\0" + number(max(1, -(-len(data) // 65536)))]))
    module += section(10, vector([number(len(code) + 2) + b"\0" + code + b"\x0b" for _, _, code in functions]))
    if data:
        module += section(11, vector([b"\0\x41\0\x0b" + number(len(data)) + data]))
    return COMPONENT + section(1, module)


# Bit patterns: zeros, ones, fractions, the largest, the smallest, subnormals, infinities and NaNs, quiet, signalling and
# with payloads, of both signs.
BITS32 = (0x00000000, 0x80000000, 0x3F800000, 0xBFC00000, 0x40490FDB, 0x7F7FFFFF, 0x00800000, 0x00000001, 0x4F000000,
          0x7F800000, 0xFF800000, 0x7FC00000, 0xFFC00000, 0x7FC12345, 0x7FA00001, 0xFFA54321)
BITS64 = (0x0000000000000000, 0x8000000000000000, 0x3FF0000000000000, 0xBFF8000000000000, 0x400921FB54442D18,
          0x7FEFFFFFFFFFFFFF, 0x0010000000000000, 0x0000000000000001, 0x43E0000000000000, 0x7FF0000000000000,
          0xFFF0000000000000, 0x7FF8000000000000, 0xFFF8000000000000, 0x7FF8000000012345, 0x7FF4000000000001,
          0xFFF4000000054321)


def floats():
    """Every float operation on constants, which the compiler may work out itself: with software floats on Nacre and the
    processor's on Linux."""
    functions = []
    for kind, const, bits, pack, first_unary, first_binary in (
            (F32, b"\x43", BITS32, "<I", 0x8B, 0x92), (F64, b"\x44", BITS64, "<Q", 0x99, 0xA0)):
        values = [const + struct.pack(pack, value) for value in bits]
        for a in values:
            # abs, neg, ceil, floor, trunc, nearest, sqrt.
            functions += [((), kind, a + bytes([first_unary + op])) for op in range(7)]
            # add, sub, mul, div, min, max, copysign.
            functions += [((), kind, a + b + bytes([first_binary + op])) for b in values for op in range(7)]
    # demote, promote, and the saturating truncations to i32 and from it.
    functions += [((), F32, b"\x44" + struct.pack("<Q", value) + b"\xb6") for value in BITS64]
    functions += [((), F64, b"\x43" + struct.pack("<I", value) + b"\xbb") for value in BITS32]
    functions += [((), I32, b"\x43" + struct.pack("<I", value) + b"\xfc\x00") for value in BITS32]
    functions += [((), I32, b"\x44" + struct.pack("<Q", value) + b"\xfc\x02") for value in BITS64]
    return component(functions)


def work(index, steps):
    """A function of two numbers that loads, stores, shifts and multiplies, each a little unlike the others."""
    code = bytearray(b"\x20\0")
    for step in range(steps):
        k = (index * 31 + step * 7) % 63
        # local.get 1, add; i32.const k, mul; local.tee 0; i32.load; local.get 0, xor; i32.const k, rotl; store and load.
        code += b"\x20\x01\x6a\x41" + bytes([k]) + b"\x6c\x22\0\x41\xff\x1f\x71\x28\x02\0\x20\0\x73\x41" + bytes([k]) + b"\x77"
    return (I32, I32), I32, bytes(code)


def many():
    """Many small functions."""
    return component([work(i, 1) for i in range(6000)])


def large_data():
    """Little code, much data."""
    data = bytes((i * 131 + (i >> 8)) & 0xFF for i in range(900_000))
    return component([work(0, 4)], data)


def near_a_mebibyte():
    """About 1 MiB, nearly all of it code."""
    made = component([work(i, 12) for i in range(3600)])
    assert 900_000 < len(made) < 1_100_000, len(made)
    return made


def deep_blocks():
    """100000 blocks, one inside the other."""
    return component([((), I32, b"\x02\x40" * 100_000 + b"\x0b" * 100_000 + b"\x41\x07")])


def deep_values():
    """100000 numbers on the operand stack, then added: one expression as deep as that."""
    return component([((I32,), I32, b"\x20\0" * 100_000 + b"\x6a" * 99_999)])


def broken():
    return COMPONENT + b"\x01\xff\xff\x03\0asm"


# The name on the stick: what makes it.
MADE = {"FLOATS.WSM": floats, "MANY.WSM": many, "DATA.WSM": large_data, "MEBI.WSM": near_a_mebibyte,
        "DEEPB.WSM": deep_blocks, "DEEPV.WSM": deep_values}
