//! What the app says to the LintDrive portal: pairing this device, listing
//! the account's files, and the shapes of its answers.
const std = @import("std");

pub const default_origin = "https://drive.lintlabs.org";
pub const store = "personal";
/// Larger files go straight to storage in parts.
pub const single_request_bytes: u64 = 64 * 1024 * 1024;

pub const Pairing = struct {
    device_code: []const u8,
    user_code: []const u8,
    expires_in: u64 = 300,
    interval: u64 = 2,
};

pub const Token = struct { access_token: []const u8 };

pub const File = struct { name: []const u8, size_bytes: u64 };

pub const Listing = struct {
    files: struct { objects: []const File, next_after: ?[]const u8 = null },
    quota: struct { limit_bytes: u64, used_bytes: u64, reserved_bytes: u64 = 0, available_bytes: u64 = 0 },
};

pub const DirectUpload = struct { id: []const u8, part_bytes: u64, parts: []const []const u8 };

pub fn parse(comptime T: type, arena: std.mem.Allocator, body: []const u8) ?T {
    // An answer's bytes are only lent for the callback, so every string is
    // copied into `arena` instead of pointing into them.
    return std.json.parseFromSliceLeaky(T, arena, body, .{ .ignore_unknown_fields = true, .allocate = .alloc_always }) catch null;
}

/// The portal takes letters, digits, periods, dashes and underscores: any
/// other character becomes a dash, so no file has to be renamed by hand.
pub fn objectName(buf: *[100]u8, path: []const u8) []const u8 {
    const base = std.fs.path.basename(path);
    var n: usize = 0;
    for (base) |ch| {
        if (n == buf.len) break;
        const ok = std.ascii.isAlphanumeric(ch) or ch == '.' or ch == '-' or ch == '_';
        const out: u8 = if (ok) ch else '-';
        if (out == '-' and n > 0 and buf[n - 1] == '-') continue;
        // "notes (v2).txt" becomes "notes-v2.txt", not "notes-v2-.txt".
        if (out == '.' and n > 0 and buf[n - 1] == '-') n -= 1;
        buf[n] = out;
        n += 1;
    }
    while (n > 0 and (buf[n - 1] == '.' or buf[n - 1] == '-')) n -= 1;
    var start: usize = 0;
    while (start < n and !std.ascii.isAlphanumeric(buf[start])) start += 1;
    if (start == n) return "file";
    return buf[start..n];
}

pub fn formatBytes(buf: []u8, bytes: u64) []const u8 {
    const b: f64 = @floatFromInt(bytes);
    const out = if (bytes >= 1_000_000_000)
        std.fmt.bufPrint(buf, "{d:.1} GB", .{b / 1e9})
    else if (bytes >= 1_000_000)
        std.fmt.bufPrint(buf, "{d:.1} MB", .{b / 1e6})
    else if (bytes >= 1_000)
        std.fmt.bufPrint(buf, "{d:.0} KB", .{b / 1e3})
    else
        std.fmt.bufPrint(buf, "{d} bytes", .{bytes});
    return out catch "";
}

test "file names are made safe without asking" {
    var buf: [100]u8 = undefined;
    try std.testing.expectEqualStrings("My-report-final.pdf", objectName(&buf, "/home/a/My report (final).pdf"));
    try std.testing.expectEqualStrings("notes.md", objectName(&buf, "notes.md"));
    try std.testing.expectEqualStrings("env", objectName(&buf, "/x/.env"));
    try std.testing.expectEqualStrings("file", objectName(&buf, "/x/???"));
}

test "sizes read as people write them" {
    var buf: [32]u8 = undefined;
    try std.testing.expectEqualStrings("1.5 GB", formatBytes(&buf, 1_500_000_000));
    try std.testing.expectEqualStrings("11.5 MB", formatBytes(&buf, 11_534_459));
    try std.testing.expectEqualStrings("9 bytes", formatBytes(&buf, 9));
}
