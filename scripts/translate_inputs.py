"""Components made here for the boot `x86-full-translate` (scripts/test-matrix.py): what `translate` on Nacre and the
compiler tool on Linux must make the same bytes of. Each is one core module, not instantiated: the compiler compiles every
function of it all the same. Nothing here is random."""
import struct

COMPONENT = b"\0asm\x0d\0\x01\0"
I32, I64, F32, F64 = 0x7F, 0x7E, 0x7D, 0x7C


def number(n):
    """Unsigned LEB128."""
    out = bytearray()
    while True:
        out.append(n & 0x7F | (0x80 if n > 0x7F else 0))
        n >>= 7
        if not n:
            return bytes(out)


def signed(n):
    """Signed LEB128."""
    out = bytearray()
    while True:
        byte, n = n & 0x7F, n >> 7
        done = n == (-1 if byte & 0x40 else 0)
        out.append(byte if done else byte | 0x80)
        if done:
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
    """Float arithmetic, comparisons, conversions and reinterpretations of constants, zeros, infinities and NaNs among them.
    A compiler that works any of these out itself does so with software floats on Nacre and the processor's on Linux; that
    the two results are equal says that they agree on what is here, and no more."""
    functions = []
    for kind, const, bits, pack, first_unary, first_binary, first_comparison in (
            (F32, b"\x43", BITS32, "<I", 0x8B, 0x92, 0x5B), (F64, b"\x44", BITS64, "<Q", 0x99, 0xA0, 0x61)):
        values = [const + struct.pack(pack, value) for value in bits]
        for a in values:
            # abs, neg, ceil, floor, trunc, nearest, sqrt.
            functions += [((), kind, a + bytes([first_unary + op])) for op in range(7)]
            # add, sub, mul, div, min, max, copysign.
            functions += [((), kind, a + b + bytes([first_binary + op])) for b in values for op in range(7)]
            # eq, ne, lt, gt, le, ge.
            functions += [((), I32, a + b + bytes([first_comparison + op])) for b in values for op in range(6)]
    f32s = [b"\x43" + struct.pack("<I", value) for value in BITS32]
    f64s = [b"\x44" + struct.pack("<Q", value) for value in BITS64]
    # demote and promote.
    functions += [((), F32, a + b"\xb6") for a in f64s]
    functions += [((), F64, a + b"\xbb") for a in f32s]
    # To i32 and i64, signed and not: the truncations that trap (worked out or not, never run here) and the saturating ones.
    for values, first_i32, first_i64, saturating in ((f32s, 0xA8, 0xAE, (0, 1, 4, 5)), (f64s, 0xAA, 0xB0, (2, 3, 6, 7))):
        for a in values:
            functions += [((), I32, a + bytes([first_i32 + sign])) for sign in range(2)]
            functions += [((), I64, a + bytes([first_i64 + sign])) for sign in range(2)]
            functions += [((), I32, a + b"\xfc" + bytes([op])) for op in saturating[:2]]
            functions += [((), I64, a + b"\xfc" + bytes([op])) for op in saturating[2:]]
    # From integers, signed and not: those that round among them.
    whole = (0, 1, -1, 0x7FFFFFFF, -0x80000000, 16_777_217, 0x7FFFFFBF, -16_777_219)
    longs = whole + (0x7FFFFFFFFFFFFFFF, -0x8000000000000000, 9_007_199_254_740_993, 0x7FFFFFDFFFFFFFFF)
    for opcode, result, values, const in ((0xB2, F32, whole, b"\x41"), (0xB4, F32, longs, b"\x42"),
                                          (0xB7, F64, whole, b"\x41"), (0xB9, F64, longs, b"\x42")):
        functions += [((), result, const + signed(value) + bytes([opcode + sign])) for value in values for sign in range(2)]
    # Reinterpretations, both ways.
    functions += [((), I32, a + b"\xbc") for a in f32s] + [((), I64, a + b"\xbd") for a in f64s]
    functions += [((), F32, b"\x41" + signed(value) + b"\xbe") for value in whole]
    functions += [((), F64, b"\x42" + signed(value) + b"\xbf") for value in longs]
    # Many to a function, each stored in a place of its own: a function costs the compiler kilobytes of heap. Those that
    # trap stay alone, or the rest of a function would be code never reached.
    alone = [f for f in functions if f[2][-1] in range(0xA8, 0xB2)]
    rest = [f for f in functions if f[2][-1] not in range(0xA8, 0xB2)]
    stores = {I32: b"\x36\x02", I64: b"\x37\x03", F32: b"\x38\x02", F64: b"\x39\x03"}
    for start in range(0, len(rest), 64):
        code = b"".join(b"\x41\0" + e + stores[result] + number(8 * place)
                        for place, (_, result, e) in enumerate(rest[start:start + 64]))
        alone.append(((), I32, code + b"\x41\0"))
    return component(alone)


def work(index, steps):
    """A function of two numbers that loads, stores, shifts and multiplies, each a little unlike the others."""
    code = bytearray(b"\x20\0")
    for step in range(steps):
        k = (index * 31 + step * 7) % 63
        # local.get 1, add; i32.const k, mul; local.tee 0; i32.load; local.get 0, xor; i32.const k, rotl; store and load.
        code += b"\x20\x01\x6a\x41" + bytes([k]) + b"\x6c\x22\0\x41\xff\x1f\x71\x28\x02\0\x20\0\x73\x41" + bytes([k]) + b"\x77"
    return (I32, I32), I32, bytes(code)


def tiny():
    """The least there is: one function of one number."""
    return component([((), I32, b"\x41\x07")])


def many():
    """Many small functions."""
    return component([work(i, 1) for i in range(2000)])


def large_data():
    """Little code, much data."""
    data = bytes((i * 131 + (i >> 8)) & 0xFF for i in range(900_000))
    return component([work(0, 4)], data)


def near_a_mebibyte():
    """About 1 MiB, nearly all of it code."""
    made = component([work(i, 12) for i in range(3600)])
    assert 900_000 < len(made) < 1_100_000, len(made)
    return made


def of_functions(count):
    """`count` functions as those of `near_a_mebibyte`: the translator's memory grows by some 7 KiB a function."""
    return component([work(i, 12) for i in range(count)])


def over_the_most():
    """Under the 4 MiB the translator reads, and over the 8 MiB it may write (a compiled file has about 2.15 times the bytes of
    a component of such functions): `x86-full-translate-jaq`, which also checks on Linux that it is."""
    made = component([work(i, 12) for i in range(15_800)])
    assert 3_900_000 < len(made) < 4 << 20, len(made)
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
MADE = {"TINY.WSM": tiny, "FLOATS.WSM": floats, "MANY.WSM": many, "DATA.WSM": large_data, "MEBI.WSM": near_a_mebibyte,
        "DEEPB.WSM": deep_blocks, "DEEPV.WSM": deep_values}
