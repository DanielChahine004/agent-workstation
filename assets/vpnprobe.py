# Run on the Windows Python as `python.exe -I -c SCRIPT PROCESS INTERFACE` (either may be empty). Reads only.
# Prints JSON: {"process_start": unix seconds or null, "interface_up": bool}, each only when asked for.
import ctypes, fnmatch, json, sys
from ctypes import wintypes as w

kernel = ctypes.WinDLL("kernel32", use_last_error=True)


def fail(what, code=None):
    raise SystemExit("%s failed: Windows error %d" % (what, ctypes.get_last_error() if code is None else code))


class Entry(ctypes.Structure):
    _fields_ = [("size", w.DWORD), ("usage", w.DWORD), ("pid", w.DWORD), ("heap", ctypes.c_size_t), ("module", w.DWORD),
                ("threads", w.DWORD), ("parent", w.DWORD), ("priority", w.LONG), ("flags", w.DWORD), ("exe", w.WCHAR * 260)]


def process_start(name):
    """The start time of the oldest process called `name` (with or without .exe); None when none runs."""
    kernel.CreateToolhelp32Snapshot.restype = w.HANDLE
    kernel.OpenProcess.restype = w.HANDLE
    snap = kernel.CreateToolhelp32Snapshot(2, 0)
    if snap in (None, w.HANDLE(-1).value):
        fail("CreateToolhelp32Snapshot")
    e = Entry(size=ctypes.sizeof(Entry))
    pids, more = [], kernel.Process32FirstW(w.HANDLE(snap), ctypes.byref(e))
    want = name.casefold()
    while more:
        if e.exe.casefold() in (want, want + ".exe"):
            pids.append(e.pid)
        more = kernel.Process32NextW(w.HANDLE(snap), ctypes.byref(e))
    kernel.CloseHandle(w.HANDLE(snap))
    starts = []
    for pid in pids:
        h = kernel.OpenProcess(0x1000, False, pid)  # PROCESS_QUERY_LIMITED_INFORMATION
        if not h:
            fail("OpenProcess of %s (pid %d)" % (name, pid))
        times = [w.FILETIME() for _ in range(4)]
        if not kernel.GetProcessTimes(w.HANDLE(h), *[ctypes.byref(t) for t in times]):
            fail("GetProcessTimes")
        kernel.CloseHandle(w.HANDLE(h))
        ticks = (times[0].dwHighDateTime << 32) | times[0].dwLowDateTime
        starts.append(ticks / 1e7 - 11644473600)
    return min(starts) if starts else None


class Adapter(ctypes.Structure):
    pass


Adapter._fields_ = [("length", w.ULONG), ("index", w.DWORD), ("next", ctypes.POINTER(Adapter)), ("name", ctypes.c_char_p),
                    ("unicast", ctypes.c_void_p), ("anycast", ctypes.c_void_p), ("multicast", ctypes.c_void_p), ("dns", ctypes.c_void_p),
                    ("suffix", w.LPWSTR), ("description", w.LPWSTR), ("friendly", w.LPWSTR), ("mac", ctypes.c_ubyte * 8),
                    ("mac_len", w.ULONG), ("flags", w.ULONG), ("mtu", w.ULONG), ("type", w.ULONG), ("status", ctypes.c_int)]


def interface_up(pattern):
    """Is an interface whose name or description matches `pattern` (* and ?, any case) connected?"""
    get = ctypes.WinDLL("iphlpapi").GetAdaptersAddresses
    size = w.ULONG(1 << 16)
    for _ in range(4):
        buf = ctypes.create_string_buffer(size.value)
        rc = get(0, 0x0E, None, buf, ctypes.byref(size))  # no anycast, multicast or DNS lists
        if rc != 111:  # ERROR_BUFFER_OVERFLOW: `size` now holds what is needed
            break
    if rc != 0:
        fail("GetAdaptersAddresses", rc)
    p = ctypes.cast(buf, ctypes.POINTER(Adapter))
    want = pattern.casefold()
    while p:
        a = p.contents
        if a.status == 1 and any(fnmatch.fnmatchcase((n or "").casefold(), want) for n in (a.friendly, a.description)):
            return True
        p = a.next
    return False


process, interface = sys.argv[1], sys.argv[2]
out = {}
if process:
    out["process_start"] = process_start(process)
if interface:
    out["interface_up"] = interface_up(interface)
print(json.dumps(out))
