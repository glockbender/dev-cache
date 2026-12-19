#!/usr/bin/env python3
"""Copy a folder to another volume, keeping the holes of sparse files.

    scripts/sparse-copy.py SRC DST     DST must not exist yet

Made for moving tart VMs off the internal disk (see README). A VM disk is a
sparse 50 GB file holding about 33 GB of data. Measured on macOS 27 from the
internal disk to an encrypted APFS volume on a USB4 SSD, with such a VM disk:

- `dd conv=sparse` keeps some holes and fills others: 37 to 48 GB;
- `cp` copied it at about 5 MB/s;
- this script copies only the data extents that SEEK_DATA and SEEK_HOLE
  report, at the same offsets: 32.7 GB of 32.7 GB, in 44 s with the
  check and the flush.

On a small sparse test file, `ditto` wrote the holes out as zeros.

The copy is built at DST.partial and renamed to DST only after the contents
of every regular file compare equal to the original and every file and folder
is flushed to the drive (F_FULLFSYNC), so a run that stops halfway never
leaves a complete-looking DST. Modes, times and symlinks (those to folders
too) are copied but not compared; extended attributes and ACLs are not
copied. APFS clones cannot be shared across volumes, so two VMs cloned from
one base take twice the space after the move.
"""

import errno
import fcntl
import os
import stat
import sys

CHUNK = 8 << 20


class Failed(Exception):
    """A check failed; the message says which."""


def full_sync(path):
    """Flushes a file or folder to the drive, not just to its cache."""
    fd = os.open(path, os.O_RDONLY)
    try:
        fcntl.fcntl(fd, fcntl.F_FULLFSYNC)
    finally:
        os.close(fd)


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
                except OSError as e:
                    if e.errno != errno.ENXIO:
                        raise
                    break  # only a hole is left
                end = os.lseek(src_fd, start, os.SEEK_HOLE)
                off = start
                while off < end:
                    buf = os.pread(src_fd, min(CHUNK, end - off), off)
                    if not buf:
                        raise Failed(f"{src} is shorter than its extents")
                    os.pwrite(dst_fd, buf, off)
                    off += len(buf)
                pos = end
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


def keep_times(src, dst):
    st = os.lstat(src)
    os.utime(dst, ns=(st.st_atime_ns, st.st_mtime_ns), follow_symlinks=False)


def raise_error(error):
    raise error


def copy_tree(src, dst):
    """Copies src to the new folder dst.

    Returns the copied regular files as (source, copy) pairs, the folders
    made, and the number of symlinks made.
    """
    files, dirs, links = [], [], 0
    for root, dirnames, filenames in os.walk(src, onerror=raise_error):
        target = os.path.normpath(os.path.join(dst, os.path.relpath(root, src)))
        os.mkdir(target)
        dirs.append((root, target))
        # os.walk lists a symlink to a folder among the folders, without
        # entering it; it would be dropped without this.
        dir_links = [n for n in dirnames if os.path.islink(os.path.join(root, n))]
        for name in dir_links + filenames:
            s, d = os.path.join(root, name), os.path.join(target, name)
            mode = os.lstat(s).st_mode
            if stat.S_ISLNK(mode):
                os.symlink(os.readlink(s), d)
                links += 1
            elif stat.S_ISREG(mode):
                copy_extents(s, d)
                os.chmod(d, stat.S_IMODE(mode))
                files.append((s, d))
            else:
                raise Failed(f"{s} is not a regular file, folder or symlink")
            keep_times(s, d)
    for s, d in reversed(dirs):
        os.chmod(d, stat.S_IMODE(os.stat(s).st_mode))
        keep_times(s, d)
    return files, [d for _, d in dirs], links


def gb(n):
    return f"{n / 1e9:.1f} GB"


def main(argv):
    if len(argv) != 3:
        sys.exit(__doc__)
    src, dst = (os.path.abspath(p) for p in argv[1:])
    partial = dst + ".partial"
    if not os.path.isdir(src) or os.path.islink(src):
        sys.exit(f"sparse-copy: {src} is not a folder")
    if os.path.lexists(dst):
        sys.exit(f"sparse-copy: {dst} exists; choose a new path")
    if os.path.lexists(partial):
        sys.exit(f"sparse-copy: {partial} exists, left by a copy that did not finish; trash it first")

    try:
        files, dirs, links = copy_tree(src, partial)
        used_src = used_dst = 0
        for s, d in files:
            if not same_content(s, d):
                raise Failed(f"{d} differs from {s}")
            full_sync(d)
            used_src += os.stat(s).st_blocks * 512
            used_dst += os.stat(d).st_blocks * 512
        for d in reversed(dirs):
            full_sync(d)
        os.rename(partial, dst)
        full_sync(os.path.dirname(dst))
    except (OSError, Failed, KeyboardInterrupt) as e:
        reason = "interrupted" if isinstance(e, KeyboardInterrupt) else str(e)
        left = f"; the partial copy is at {partial}, trash it" if os.path.lexists(partial) else ""
        sys.exit(f"sparse-copy: {reason}{left}")
    print(
        f"copied {len(files)} files and {links} symlinks, file contents compared equal; "
        f"allocated {gb(used_src)} -> {gb(used_dst)}"
    )


if __name__ == "__main__":
    main(sys.argv)
