//! Starting, checking and stopping the JuiceFS mount behind the drive:
//! the same commands and checks as the Rust desktop app's `lintdrive-core`.
const std = @import("std");
const builtin = @import("builtin");

pub const Cache = struct {
    file_opens: bool = true,
    directory_listings: bool = true,
    /// Saves return from local disk and upload afterwards.
    background_uploads: bool = false,
};

pub const Error = error{
    InvalidMetadataEndpoint,
    InvalidMountPoint,
    OccupiedMountPoint,
    PrepareMountPoint,
    Launch,
    CommandFailed,
    UnexpectedVersion,
};

pub fn message(e: Error) []const u8 {
    return switch (e) {
        error.InvalidMetadataEndpoint => "Use a Postgres endpoint with no password and an encrypted connection, or an absolute SQLite endpoint.",
        error.InvalidMountPoint => "Use an absolute folder path or an unused Windows drive letter.",
        error.OccupiedMountPoint => "Choose an empty folder or an unused drive letter.",
        error.PrepareMountPoint => "Could not prepare the mount point.",
        error.Launch => "Could not start JuiceFS.",
        error.CommandFailed => "JuiceFS reported a failure.",
        error.UnexpectedVersion => "JuiceFS returned an unexpected version response.",
    };
}

fn driveLetter(path: []const u8) bool {
    return builtin.os.tag == .windows and path.len == 2 and std.ascii.isAlphabetic(path[0]) and path[1] == ':';
}

/// A Postgres URL with a user, no password and an encrypted connection, or
/// an absolute SQLite path.
pub fn validEndpoint(endpoint: []const u8) bool {
    if (std.mem.cutPrefix(u8, endpoint, "sqlite3://")) |path| {
        return std.fs.path.isAbsolute(path) and std.mem.indexOfAny(u8, path, "?#\n\r") == null;
    }
    const rest = std.mem.cutPrefix(u8, endpoint, "postgres://") orelse
        std.mem.cutPrefix(u8, endpoint, "postgresql://") orelse return false;
    if (std.mem.indexOfAny(u8, rest, "#\n\r ") != null) return false;
    var parts = std.mem.splitScalar(u8, rest, '?');
    const location = parts.first();
    const query = parts.rest();
    const at = std.mem.lastIndexOfScalar(u8, location, '@') orelse return false;
    const user = location[0..at];
    if (user.len == 0 or std.mem.indexOfScalar(u8, user, ':') != null) return false;
    const slash = std.mem.indexOfScalarPos(u8, location, at, '/') orelse return false;
    if (slash == at + 1 or slash + 1 >= location.len) return false;
    if (query.len == 0) return std.mem.indexOfScalar(u8, rest, '?') == null;
    const mode = std.mem.cutPrefix(u8, query, "sslmode=") orelse return false;
    return std.mem.eql(u8, mode, "require") or std.mem.eql(u8, mode, "verify-ca") or std.mem.eql(u8, mode, "verify-full");
}

fn prepareMountPoint(io: std.Io, path: []const u8) Error!void {
    if (driveLetter(path)) {
        var root: [3]u8 = .{ path[0], ':', '\\' };
        std.Io.Dir.accessAbsolute(io, &root, .{}) catch return;
        return error.OccupiedMountPoint;
    }
    if (!std.fs.path.isAbsolute(path)) return error.InvalidMountPoint;
    std.Io.Dir.cwd().createDirPath(io, path) catch return error.PrepareMountPoint;
    var dir = std.Io.Dir.openDirAbsolute(io, path, .{ .iterate = true }) catch return error.PrepareMountPoint;
    defer dir.close(io);
    var entries = dir.iterate();
    if ((entries.next(io) catch return error.PrepareMountPoint) != null) return error.OccupiedMountPoint;
}

/// "juicefs version …", as the binary reports it.
pub fn probe(gpa: std.mem.Allocator, io: std.Io, binary: []const u8) Error![]u8 {
    const r = std.process.run(gpa, io, .{ .argv = &.{ binary, "--version" }, .stdout_limit = .limited(4096), .stderr_limit = .limited(4096) }) catch return error.Launch;
    defer gpa.free(r.stderr);
    errdefer gpa.free(r.stdout);
    if (!r.term.success()) return error.CommandFailed;
    const version = std.mem.trim(u8, r.stdout, " \t\r\n");
    if (!std.mem.startsWith(u8, version, "juicefs version ") or version.len > 120 or std.mem.indexOfScalar(u8, version, '\n') != null)
        return error.UnexpectedVersion;
    const owned = gpa.dupe(u8, version) catch return error.Launch;
    gpa.free(r.stdout);
    return owned;
}

pub fn mount(io: std.Io, binary: []const u8, endpoint: []const u8, mount_point: []const u8, cache: Cache) Error!std.process.Child {
    if (!validEndpoint(endpoint)) return error.InvalidMetadataEndpoint;
    try prepareMountPoint(io, mount_point);
    var argv: [16][]const u8 = undefined;
    var n: usize = 0;
    for ([_][]const u8{ binary, "mount", "--backup-meta", "0", "--no-usage-report", "--no-syslog", "--hide-internal" }) |a| {
        argv[n] = a;
        n += 1;
    }
    if (cache.file_opens) {
        argv[n] = "--open-cache=1s";
        n += 1;
    }
    if (builtin.os.tag == .linux and cache.directory_listings) {
        argv[n] = "--readdir-cache";
        argv[n + 1] = "--skip-dir-mtime=0s";
        n += 2;
    }
    if (cache.background_uploads) {
        argv[n] = "--writeback";
        n += 1;
    }
    argv[n] = endpoint;
    argv[n + 1] = mount_point;
    n += 2;
    return std.process.spawn(io, .{ .argv = argv[0..n], .stdin = .ignore, .stdout = .ignore, .stderr = .ignore }) catch error.Launch;
}

pub fn unmount(gpa: std.mem.Allocator, io: std.Io, binary: []const u8, mount_point: []const u8) Error!void {
    const r = std.process.run(gpa, io, .{ .argv = &.{ binary, "umount", mount_point }, .stdout_limit = .limited(4096), .stderr_limit = .limited(4096) }) catch return error.Launch;
    gpa.free(r.stdout);
    gpa.free(r.stderr);
    if (!r.term.success()) return error.CommandFailed;
}

/// A mounted volume shows JuiceFS's `.stats` file at its root.
pub fn isMounted(io: std.Io, mount_point: []const u8) bool {
    var buf: [std.fs.max_path_bytes]u8 = undefined;
    const sep = if (driveLetter(mount_point)) "\\" else "/";
    const stats = std.fmt.bufPrint(&buf, "{s}{s}.stats", .{ mount_point, sep }) catch return false;
    const st = std.Io.Dir.cwd().statFile(io, stats, .{}) catch return false;
    return st.kind == .file;
}

/// Shows the mounted folder in the system's file manager.
pub fn openFolder(io: std.Io, path: []const u8) bool {
    var root_buf: [3]u8 = undefined;
    const target = if (driveLetter(path)) blk: {
        root_buf = .{ path[0], ':', '\\' };
        break :blk root_buf[0..];
    } else path;
    const opener = switch (builtin.os.tag) {
        .macos => "/usr/bin/open",
        .windows => "explorer.exe",
        else => "xdg-open",
    };
    _ = std.process.spawn(io, .{ .argv = &.{ opener, target }, .stdin = .ignore, .stdout = .ignore, .stderr = .ignore }) catch return false;
    return true;
}

pub fn mountHelp() []const u8 {
    return switch (builtin.os.tag) {
        .macos => "Check that macFUSE is installed and that the volume is reachable.",
        .windows => "Check that WinFsp is installed and that the volume is reachable.",
        else => "Check that FUSE is available and that the volume is reachable.",
    };
}

test "endpoints: Postgres needs a user, no password and TLS when a query is given" {
    const t = std.testing;
    try t.expect(validEndpoint("postgres://drive@db.example/lintdrive?sslmode=require"));
    try t.expect(validEndpoint("postgresql://drive@db.example/lintdrive"));
    try t.expect(validEndpoint("sqlite3:///var/lib/drive.db"));
    try t.expect(!validEndpoint("postgres://drive:secret@db.example/lintdrive"));
    try t.expect(!validEndpoint("postgres://drive@db.example/lintdrive?sslmode=disable"));
    try t.expect(!validEndpoint("postgres://db.example/lintdrive"));
    try t.expect(!validEndpoint("postgres://drive@db.example/"));
    try t.expect(!validEndpoint("sqlite3://relative.db"));
    try t.expect(!validEndpoint("redis://drive@db.example/1"));
}
