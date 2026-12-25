"""Print every DLL and function a PE file imports (regular and delay-loaded), grouped by DLL.

Used by the Build workflow so a new Windows 10+ import is visible in the log before users on older Windows
meet it as a missing-DLL or entry-point error at startup.
"""
import struct
import sys


def dlls(path):
    d = open(path, "rb").read()
    e = struct.unpack_from("<I", d, 0x3C)[0]
    if d[e:e + 4] != b"PE\0\0":
        return []
    nsec = struct.unpack_from("<H", d, e + 6)[0]
    optsz = struct.unpack_from("<H", d, e + 20)[0]
    opt = e + 24
    magic = struct.unpack_from("<H", d, opt)[0]
    dd = opt + (112 if magic == 0x20B else 96)
    secs = []
    soff = opt + optsz
    for i in range(nsec):
        o = soff + i * 40
        vsz, va, rawsz, rp = struct.unpack_from("<IIII", d, o + 8)
        secs.append((va, max(vsz, rawsz), rp))

    def off(rva):
        for va, sz, rp in secs:
            if va <= rva < va + sz:
                return rp + rva - va
        return None

    def cstr(rva):
        o = off(rva)
        return d[o:d.index(b"\0", o)].decode() if o is not None else "?"

    def thunks(rva):
        names = []
        while rva:
            o = off(rva)
            if o is None:
                break
            val, = struct.unpack_from("<Q", d, o)
            if val == 0:
                break
            names.append("#" + str(val & 0xFFFF) if val >> 63 else cstr((val & 0x7FFFFFFF) + 2))
            rva += 8
        return names

    out = []
    # Import descriptors: 20 bytes each; OriginalFirstThunk is the INT RVA.
    rva = struct.unpack_from("<I", d, dd + 8)[0]
    while rva:
        o = off(rva)
        if o is None:
            break
        int_rva, name_rva = struct.unpack_from("<II", d, o)[0], struct.unpack_from("<I", d, o + 12)[0]
        if name_rva == 0:
            break
        out.append(("import", cstr(name_rva), thunks(int_rva or struct.unpack_from("<I", d, o + 16)[0])))
        rva += 20
    # Delay-load descriptors: 32 bytes each; DllNameRVA at +4, DelayImportNameTableRVA at +16.
    rva = struct.unpack_from("<I", d, dd + 13 * 8)[0]
    while rva:
        o = off(rva)
        if o is None:
            break
        name_rva = struct.unpack_from("<I", d, o + 4)[0]
        if name_rva == 0:
            break
        out.append(("delay", cstr(name_rva), thunks(struct.unpack_from("<I", d, o + 16)[0])))
        rva += 32
    return out


for p in sys.argv[1:]:
    print("==", p)
    for kind, name, funcs in sorted(dlls(p)):
        print(f"  {kind}: {name}: {', '.join(sorted(funcs))}")
