#!/usr/bin/env python3
"""Copy a folder to another volume, keeping the holes of sparse files.

    scripts/sparse-copy.py SRC DST     DST must not exist yet

Made for moving tart VMs off the internal disk (see README). A VM disk is a
sparse 50 GB file holding about 33 GB of data. Measured on macOS 27 from the
internal disk to an encrypted APFS volume on a USB4 SSD, with such a VM disk:

- `dd conv=sparse` keeps some holes and fills others: 37 to 48 GB;
- `cp` copied it at about 5 MB/s;
- this script copies only the data extents that SEEK_DATA and SEEK_HOLE
  report, at the same offsets: 32.7 GB of 32.7 GB, in 47 s with the check.

On a small sparse test file, `ditto` wrote the holes out as zeros.

Then it compares every copied file with its original, byte for byte, and
fails if any differs. APFS clones cannot be shared across volumes, so two VMs
cloned from one base take twice the space after the move.
"""

import os
import stat
import sys

CHUNK = 8 << 20


def copy_extents(src, dst):
    """Copies the data extents of src into a new file dst of the same length."""
    src_fd = os.open(src, os.O_RDONLY)
    try:
        size = os.fstat(src_fd).st_size
        dst_fd = os.open(dst, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        try:
            os.ftruncate(dst_fd, size)
            pos = 0
            while pos < size:
                try:
                    start = os.lseek(src_fd, pos, os.SEEK_DATA)
                except OSError:
                    break  # ENXIO: only a hole is left
                end = os.lseek(src_fd, start, os.SEEK_HOLE)
                off = start
                while off < end:
                    buf = os.pread(src_fd, min(CHUNK, end - off), off)
                    if not buf:
                        raise OSError(f"{src}: shorter than its extents")
                    os.pwrite(dst_fd, buf, off)
                    off += len(buf)
                pos = end
            os.fsync(dst_fd)
        finally:
            os.close(dst_fd)
    finally:
        os.close(src_fd)


def same_content(a, b):
    """Whether two files hold the same bytes."""
    with open(a, "rb") as fa, open(b, "rb") as fb:
        while True:
            x, y = fa.read(CHUNK), fb.read(CHUNK)
            if x != y:
                return False
            if not x:
                return True


def gb(n):
    return f"{n / 1e9:.1f} GB"


def main(argv):
    if len(argv) != 3:
        sys.exit(__doc__)
    src, dst = (os.path.abspath(p) for p in argv[1:])
    if not os.path.isdir(src) or os.path.islink(src):
        sys.exit(f"{src} is not a folder")
    if os.path.lexists(dst):
        sys.exit(f"{dst} exists; choose a new path")

    files = []
    dirs = []
    for root, _, names in os.walk(src):
        rel = os.path.relpath(root, src)
        target = os.path.normpath(os.path.join(dst, rel))
        os.mkdir(target)
        dirs.append((root, target))
        for name in names:
            s, d = os.path.join(root, name), os.path.join(target, name)
            mode = os.lstat(s).st_mode
            if stat.S_ISLNK(mode):
                os.symlink(os.readlink(s), d)
            elif stat.S_ISREG(mode):
                copy_extents(s, d)
                os.chmod(d, stat.S_IMODE(mode))
                files.append((s, d))
            else:
                sys.exit(f"{s}: not a regular file, folder or symlink; nothing else is copied")
            st = os.lstat(s)
            os.utime(d, ns=(st.st_atime_ns, st.st_mtime_ns), follow_symlinks=False)
    for s, d in reversed(dirs):
        st = os.stat(s)
        os.chmod(d, stat.S_IMODE(st.st_mode))
        os.utime(d, ns=(st.st_atime_ns, st.st_mtime_ns))

    used_src = used_dst = 0
    for s, d in files:
        if not same_content(s, d):
            sys.exit(f"{d} differs from {s}; trash {dst} and look into it")
        used_src += os.stat(s).st_blocks * 512
        used_dst += os.stat(d).st_blocks * 512
    print(
        f"copied {len(files)} files, contents compared equal; "
        f"allocated {gb(used_src)} -> {gb(used_dst)}"
    )


if __name__ == "__main__":
    main(sys.argv)
