const std = @import("std");
const drive_module = @import("drive.zig");
const Cache = drive_module.Cache;
const Drive = drive_module.Drive;

const usage =
    "lintdrive-zig-cli --probe\n" ++
    "lintdrive-zig-cli --mount ABSOLUTE_PATH [--fast-reads] [--cache-directory-listings] [--cache-file-opens]\n" ++
    "lintdrive-zig-cli --unmount ABSOLUTE_PATH\n";

pub fn main(init: std.process.Init) u8 {
    run(init) catch |err| {
        std.debug.print("LintDrive: {s}\n", .{@errorName(err)});
        return 1;
    };
    return 0;
}

fn run(init: std.process.Init) !void {
    const args = try init.minimal.args.toSlice(init.arena.allocator());
    const drive: Drive = .{
        .allocator = init.gpa,
        .io = init.io,
        .juicefs = init.environ_map.get("LINTDRIVE_JUICEFS_BIN") orelse "juicefs",
        .endpoint = init.environ_map.get("LINTDRIVE_METADATA_ENDPOINT"),
    };
    var buffer: [256]u8 = undefined;
    var stdout = std.Io.File.stdout().writer(init.io, &buffer);
    if (args.len == 1 or (args.len == 2 and std.mem.eql(u8, args[1], "--help"))) {
        try stdout.interface.writeAll(usage);
    } else if (args.len == 2 and std.mem.eql(u8, args[1], "--probe")) {
        const version = try drive.probe();
        defer init.gpa.free(version);
        try stdout.interface.writeAll(version);
    } else if (args.len >= 3 and std.mem.eql(u8, args[1], "--mount")) {
        var cache: Cache = .{};
        for (args[3..]) |option| {
            if (std.mem.eql(u8, option, "--fast-reads")) {
                cache.file_opens = true;
                cache.directory_listings = cache.directory_listings or Cache.supports_directory_listings;
            } else if (std.mem.eql(u8, option, "--cache-directory-listings")) {
                cache.directory_listings = true;
            } else if (std.mem.eql(u8, option, "--cache-file-opens")) {
                cache.file_opens = true;
            } else return error.InvalidArguments;
        }
        try drive.mount(args[2], cache);
    } else if (args.len == 3 and std.mem.eql(u8, args[1], "--unmount")) {
        try drive.unmount(args[2]);
    } else {
        try stdout.interface.writeAll(usage);
        try stdout.interface.flush();
        return error.InvalidArguments;
    }
    try stdout.interface.flush();
}
