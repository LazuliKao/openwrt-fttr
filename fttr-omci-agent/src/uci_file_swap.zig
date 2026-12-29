// SPDX-License-Identifier: Apache-2.0
// Atomic single-package file replacement with an optimistic baseline check.
const std = @import("std");
const builtin = @import("builtin");
const linux = std.os.linux;

extern "c" fn open([*:0]const u8, c_int, ...) c_int;
extern "c" fn openat(c_int, [*:0]const u8, c_int, ...) c_int;
extern "c" fn close(c_int) c_int;
extern "c" fn read(c_int, [*]u8, usize) isize;
extern "c" fn write(c_int, [*]const u8, usize) isize;
extern "c" fn fsync(c_int) c_int;
extern "c" fn fchmod(c_int, c_uint) c_int;
extern "c" fn fchown(c_int, c_uint, c_uint) c_int;
extern "c" fn flistxattr(c_int, ?[*]u8, usize) isize;
extern "c" fn renameat(c_int, [*:0]const u8, c_int, [*:0]const u8) c_int;
extern "c" fn unlinkat(c_int, [*:0]const u8, c_int) c_int;
extern "c" fn symlinkat([*:0]const u8, c_int, [*:0]const u8) c_int;
extern "c" fn mkdtemp([*:0]u8) ?[*:0]u8;
extern "c" fn rmdir([*:0]const u8) c_int;
extern "c" fn getenv([*:0]const u8) ?[*:0]const u8;
extern "c" fn __errno_location() *c_int;

const directory = if (builtin.cpu.arch == .arm or builtin.cpu.arch == .armeb) 0x4000 else 0x10000;
const nofollow = if (builtin.cpu.arch == .arm or builtin.cpu.arch == .armeb) 0x8000 else 0x20000;
const cloexec = 0x80000;
const nonblock = 0x800;
const create = 0x40;
const exclusive = 0x80;
const write_only = 1;
const temporary = ".fttr-uci.tmp";

pub const max_config = 65_536;
pub const Metadata = struct { mode: u32, uid: u32, gid: u32 };
pub const Snapshot = struct { data: []u8, metadata: Metadata, digest: [32]u8 };
pub const InstallGuard = struct {
    context: *const anyopaque,
    check: *const fn (*const anyopaque) anyerror!void,
};

fn stat(fd: c_int) !linux.Statx {
    var info: linux.Statx = undefined;
    if (linux.statx(fd, "", 0x1000, .{ .TYPE = true, .MODE = true, .NLINK = true, .UID = true, .GID = true, .SIZE = true, .MTIME = true, .CTIME = true }, &info) != 0) return error.Io;
    if (!info.mask.TYPE or !info.mask.MODE or !info.mask.NLINK or !info.mask.UID or !info.mask.GID or !info.mask.SIZE or !info.mask.MTIME or !info.mask.CTIME) return error.Io;
    return info;
}

fn hasVisibleXattrs(fd: c_int) !bool {
    // overlayfs reports the size of hidden "trusted.overlay.*" attributes for
    // flistxattr(fd, NULL, 0), but hides them when a real buffer is supplied.
    // Enumerate into a bounded buffer so copied-up config files are accepted.
    var buf: [256]u8 = undefined;
    const len = flistxattr(fd, &buf, buf.len);
    if (len < 0) {
        // ERANGE (34): more attributes than our fixed buffer; do not touch them.
        if (__errno_location().* == 34) return true;
        return error.UnsupportedFile;
    }
    return len != 0;
}

fn readAt(dir: c_int, name: [:0]const u8, out: []u8) !Snapshot {
    const fd = openat(dir, name.ptr, nofollow | cloexec | nonblock);
    if (fd < 0) return if (__errno_location().* == 2) error.NotFound else error.Io;
    defer _ = close(fd);
    const info = try stat(fd);
    if (info.mode & 0o170000 != 0o100000 or info.nlink != 1) return error.UnsupportedFile;
    // Do not discard ACLs, capabilities, or other extended attributes.
    if (try hasVisibleXattrs(fd)) return error.UnsupportedFile;
    if (info.size > max_config or info.size > out.len) return error.TooLarge;
    const len: usize = @intCast(info.size);
    var pos: usize = 0;
    while (pos < len) {
        const n = read(fd, out.ptr + pos, len - pos);
        if (n <= 0) return error.Io;
        pos += @intCast(n);
    }
    var extra: [1]u8 = undefined;
    if (read(fd, &extra, 1) != 0) return error.Conflict;
    const after = try stat(fd);
    if (info.ino != after.ino or info.size != after.size or info.mtime.sec != after.mtime.sec or info.mtime.nsec != after.mtime.nsec or info.ctime.sec != after.ctime.sec or info.ctime.nsec != after.ctime.nsec or info.mode != after.mode or info.uid != after.uid or info.gid != after.gid or info.nlink != after.nlink) return error.Conflict;
    var digest: [32]u8 = undefined;
    std.crypto.hash.sha2.Sha256.hash(out[0..len], &digest, .{});
    return .{ .data = out[0..len], .metadata = .{ .mode = info.mode & 0o7777, .uid = info.uid, .gid = info.gid }, .digest = digest };
}

/// Inventory may distinguish a missing package from a present empty file.
pub fn snapshotNamed(confdir: [:0]const u8, name: [:0]const u8, out: []u8) !Snapshot {
    const d = open(confdir.ptr, directory | nofollow | cloexec);
    if (d < 0) return error.Io;
    defer _ = close(d);
    return readAt(d, name, out);
}

/// Caller serializes this program's writers and checks relevant package fingerprints.
/// The final comparison is optimistic: a non-cooperating writer can still race
/// between this check and rename. Never use without accepting that boundary.
pub fn replace(confdir: [:0]const u8, name: [:0]const u8, expected: [32]u8, metadata: Metadata, replacement: []const u8, scratch: []u8, guard: ?InstallGuard) !void {
    if (replacement.len > max_config or metadata.mode & ~@as(u32, 0o7777) != 0) return error.InvalidValue;
    const d = open(confdir.ptr, directory | nofollow | cloexec);
    if (d < 0) return error.Io;
    defer _ = close(d);
    const fd = openat(d, temporary, write_only | create | exclusive | nofollow | cloexec, @as(c_int, 0o600));
    if (fd < 0) return error.Io;
    defer _ = close(fd);
    var installed = false;
    defer if (!installed) {
        _ = unlinkat(d, temporary, 0);
    };
    var pos: usize = 0;
    while (pos < replacement.len) {
        const n = write(fd, replacement.ptr + pos, replacement.len - pos);
        if (n <= 0) return error.Io;
        pos += @intCast(n);
    }
    if (fchown(fd, metadata.uid, metadata.gid) != 0 or fchmod(fd, metadata.mode) != 0 or fsync(fd) != 0) return error.Io;
    if (try hasVisibleXattrs(fd)) return error.UnsupportedFile;
    const written = try stat(fd);
    if (written.mode & 0o7777 != metadata.mode or written.uid != metadata.uid or written.gid != metadata.gid or written.size != replacement.len) return error.Io;
    if (guard) |g| try g.check(g.context);
    const current = try readAt(d, name, scratch);
    if (!std.mem.eql(u8, &current.digest, &expected) or !std.meta.eql(current.metadata, metadata)) return error.Conflict;
    if (renameat(d, temporary, d, name.ptr) != 0) return error.Io;
    installed = true;
    if (fsync(d) != 0) return error.CommitUncertain;
}

test "optimistic replacement checks content and preserves metadata" {
    const filename = "wireless";
    const root = std.mem.span(getenv("FTTR_TEST_TMPDIR") orelse return error.SkipZigTest);
    const suffix = "/fttr-swap-test-XXXXXX";
    if (root.len + suffix.len >= 1024) return error.TooLarge;
    var path: [1024:0]u8 = @splat(0);
    @memcpy(path[0..root.len], root);
    @memcpy(path[root.len..][0..suffix.len], suffix);
    const dir = mkdtemp(&path) orelse return error.Io;
    defer _ = rmdir(dir);
    const d = open(dir, directory | nofollow | cloexec);
    if (d < 0) return error.Io;
    defer _ = close(d);
    defer _ = unlinkat(d, filename, 0);
    const fd = openat(d, filename, write_only | create | exclusive | nofollow | cloexec, @as(c_int, 0o600));
    if (fd < 0) return error.Io;
    const original = "config wifi-iface\n";
    if (write(fd, original, original.len) != original.len) return error.Io;
    _ = close(fd);
    var buf: [1024]u8 = undefined;
    const before = try snapshotNamed(std.mem.span(dir), filename, &buf);
    var wrong = before.digest;
    wrong[0] ^= 1;
    var scratch: [1024]u8 = undefined;
    try std.testing.expectError(error.Conflict, replace(std.mem.span(dir), filename, wrong, before.metadata, "changed\n", &scratch, null));
    var wrong_metadata = before.metadata;
    wrong_metadata.mode ^= 0o100;
    if (replace(std.mem.span(dir), filename, before.digest, wrong_metadata, "changed\n", &scratch, null)) |_| {
        return error.TestUnexpectedResult;
    } else |_| {}
    try replace(std.mem.span(dir), filename, before.digest, before.metadata, "changed\n", &scratch, null);
    const after = try snapshotNamed(std.mem.span(dir), filename, &buf);
    try std.testing.expectEqualStrings("changed\n", after.data);
    try std.testing.expectEqualDeep(before.metadata, after.metadata);
    try std.testing.expectEqual(@as(c_int, 0), unlinkat(d, filename, 0));
    try std.testing.expectEqual(@as(c_int, 0), symlinkat("elsewhere", d, filename));
    try std.testing.expectError(error.Io, snapshotNamed(std.mem.span(dir), filename, &buf));
}
