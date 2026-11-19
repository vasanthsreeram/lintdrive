const std = @import("std");
const builtin = @import("builtin");

pub const Cache = struct {
    file_opens: bool = false,
    directory_listings: bool = false,

    pub const supports_directory_listings = builtin.os.tag == .linux;

    pub fn appendFlags(self: Cache, allocator: std.mem.Allocator, args: *std.ArrayList([]const u8)) !void {
        if (self.file_opens) try args.append(allocator, "--open-cache=1s");
        if (self.directory_listings) {
            if (!supports_directory_listings) return error.UnsupportedDirectoryCache;
            try args.appendSlice(allocator, &.{ "--readdir-cache", "--skip-dir-mtime=0s" });
        }
    }
};

pub const Drive = struct {
    allocator: std.mem.Allocator,
    io: std.Io,
    juicefs: []const u8,
    endpoint: ?[]const u8,

    pub fn probe(self: Drive) ![]u8 {
        const result = try self.run(&.{ self.juicefs, "--version" });
        defer self.allocator.free(result.stderr);
        errdefer self.allocator.free(result.stdout);
        const version = std.mem.trim(u8, result.stdout, " \t\r\n");
        if (!std.mem.startsWith(u8, version, "juicefs version ") or
            version.len > 120 or std.mem.findAny(u8, version, "\r\n") != null)
        {
            return error.UnexpectedVersion;
        }
        return result.stdout;
    }

    pub fn mount(self: Drive, folder: []const u8, cache: Cache) !void {
        const endpoint = self.endpoint orelse return error.MissingMetadataEndpoint;
        if (!validEndpoint(endpoint)) return error.InvalidMetadataEndpoint;
        if (!std.fs.path.isAbsolute(folder)) return error.ExpectedAbsolutePath;
        var args: std.ArrayList([]const u8) = .empty;
        defer args.deinit(self.allocator);
        try args.appendSlice(self.allocator, &.{
            self.juicefs,        "mount",       "--background",    "--backup-meta=0",
            "--no-usage-report", "--no-syslog", "--hide-internal",
        });
        try cache.appendFlags(self.allocator, &args);
        try args.appendSlice(self.allocator, &.{ endpoint, folder });
        try prepareMount(self.io, folder);
        try self.runQuiet(args.items);
        if (!try self.isMounted(folder)) return error.JuiceFSMountNotReady;
    }

    pub fn unmount(self: Drive, folder: []const u8) !void {
        if (!std.fs.path.isAbsolute(folder)) return error.ExpectedAbsolutePath;
        if (!try self.isMounted(folder)) return error.JuiceFSNotMounted;
        try self.runQuiet(&.{ self.juicefs, "umount", folder });
    }

    pub fn isMounted(self: Drive, folder: []const u8) !bool {
        const stats_path = try std.fs.path.join(self.allocator, &.{ folder, ".stats" });
        defer self.allocator.free(stats_path);
        const stat = std.Io.Dir.cwd().statFile(self.io, stats_path, .{ .follow_symlinks = false }) catch |err| switch (err) {
            error.FileNotFound, error.NotDir => return false,
            else => return err,
        };
        return stat.kind == .file;
    }

    pub fn open(self: Drive, folder: []const u8) !void {
        if (!try self.isMounted(folder)) return error.JuiceFSNotMounted;
        const command = switch (builtin.os.tag) {
            .macos => "/usr/bin/open",
            .windows => "explorer.exe",
            .linux => "xdg-open",
            else => return error.UnsupportedPlatform,
        };
        var child = try std.process.spawn(self.io, .{
            .argv = &.{ command, folder },
            .stdin = .ignore,
            .stdout = .ignore,
            .stderr = .ignore,
        });
        if (builtin.os.tag == .windows) {
            _ = try child.wait(self.io);
        } else switch (try child.wait(self.io)) {
            .exited => |status| if (status != 0) return error.FileManagerFailed,
            else => return error.FileManagerFailed,
        }
    }

    fn run(self: Drive, argv: []const []const u8) !std.process.RunResult {
        const result = try std.process.run(self.allocator, self.io, .{
            .argv = argv,
            .stdout_limit = .limited(128 * 1024),
            .stderr_limit = .limited(128 * 1024),
        });
        const success = switch (result.term) {
            .exited => |status| status == 0,
            else => false,
        };
        if (!success) {
            self.allocator.free(result.stdout);
            self.allocator.free(result.stderr);
            return error.JuiceFSCommandFailed;
        }
        return result;
    }

    fn runQuiet(self: Drive, argv: []const []const u8) !void {
        const result = try self.run(argv);
        self.allocator.free(result.stdout);
        self.allocator.free(result.stderr);
    }
};

fn prepareMount(io: std.Io, path: []const u8) !void {
    if (builtin.os.tag == .windows and path.len == 3 and path[1] == ':') {
        const directory = std.Io.Dir.cwd().openDir(io, path, .{}) catch |err| switch (err) {
            error.FileNotFound => return,
            else => return err,
        };
        directory.close(io);
        return error.MountFolderOccupied;
    }
    const cwd = std.Io.Dir.cwd();
    try cwd.createDirPath(io, path);
    const directory = try cwd.openDir(io, path, .{ .iterate = true });
    defer directory.close(io);
    var entries = directory.iterate();
    if (try entries.next(io) != null) return error.MountFolderOccupied;
}

fn validEndpoint(endpoint: []const u8) bool {
    if (std.mem.findAny(u8, endpoint, "\x00\r\n") != null) return false;
    if (std.mem.startsWith(u8, endpoint, "sqlite3://")) {
        const path = endpoint["sqlite3://".len..];
        return std.fs.path.isAbsolute(path) and std.mem.findAny(u8, path, "?#") == null;
    }
    const uri = std.Uri.parse(endpoint) catch return false;
    if (!std.mem.eql(u8, uri.scheme, "postgres") and !std.mem.eql(u8, uri.scheme, "postgresql")) return false;
    const host = uri.host orelse return false;
    const username = uri.user orelse return false;
    if (host.isEmpty() or username.isEmpty() or uri.password != null or uri.fragment != null) return false;
    var buffer: [4096]u8 = undefined;
    const database = uri.path.toRaw(&buffer) catch return false;
    if (database.len < 2 or database[0] != '/' or std.mem.findAny(u8, database, "\x00\r\n") != null) return false;
    if (uri.query) |query| {
        // Use the serialized query to reject percent-encoded delimiters that
        // can be interpreted differently by the downstream connection parser.
        return switch (query) {
            inline else => |raw| std.mem.eql(u8, raw, "sslmode=require") or
                std.mem.eql(u8, raw, "sslmode=verify-ca") or
                std.mem.eql(u8, raw, "sslmode=verify-full"),
        };
    }
    return true;
}

test "shared metadata accepts TLS and refuses embedded credentials" {
    try std.testing.expect(validEndpoint("postgres://lintdrive@db.example/lintdrive?sslmode=verify-full"));
    for ([_][]const u8{
        "postgres://user:password@db.example/lintdrive",
        "postgres://user@db.example/lintdrive?pass%77ord=value",
        "postgres://user@db.example/lintdrive?sslmode=disable",
        "postgres://user@db.example/lintdrive?sslmode=require&sslmode=disable",
        "sqlite3://relative.db",
    }) |endpoint| try std.testing.expect(!validEndpoint(endpoint));
}

test "read caching does not request writeback" {
    const allocator = std.testing.allocator;
    var args: std.ArrayList([]const u8) = .empty;
    defer args.deinit(allocator);
    try (Cache{}).appendFlags(allocator, &args);
    try std.testing.expectEqual(@as(usize, 0), args.items.len);
    if (Cache.supports_directory_listings) {
        try (Cache{ .directory_listings = true }).appendFlags(allocator, &args);
        try std.testing.expectEqual(@as(usize, 2), args.items.len);
        try std.testing.expectEqualStrings("--readdir-cache", args.items[0]);
        try std.testing.expectEqualStrings("--skip-dir-mtime=0s", args.items[1]);
        args.clearRetainingCapacity();
    }
    try (Cache{ .file_opens = true }).appendFlags(allocator, &args);
    try std.testing.expectEqual(@as(usize, 1), args.items.len);
    try std.testing.expectEqualStrings("--open-cache=1s", args.items[0]);
}
