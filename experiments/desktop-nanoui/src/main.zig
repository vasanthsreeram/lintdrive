//! LintDrive: one window showing the view in app.zig.
const std = @import("std");
const builtin = @import("builtin");
const nanoui = @import("nanoui");
const app_view = @import("app.zig");

pub const panic = nanoui.panic;
pub const std_options = nanoui.std_options;
pub const std_options_debug_threaded_io = nanoui.std_options_debug_threaded_io;

fn env(init: nanoui.Init, key: [:0]const u8) ?[]const u8 {
    const environ = if (@hasField(nanoui.Init, "minimal")) init.minimal.environ else init.environ;
    const value = std.mem.trim(u8, environ.getPosix(key) orelse return null, " ");
    return if (value.len == 0) null else value;
}

fn shouldClose(ctx: *anyopaque, _: *nanoui.Window) bool {
    const s: *app_view.State = @ptrCast(@alignCast(ctx));
    return s.shouldClose();
}

pub fn main(init: nanoui.Init) void {
    const app = nanoui.App.create(init, .{ .name = "LintDrive" }) catch return;
    defer app.destroy();
    var state: app_view.State = .{ .io = app.io, .app = app };
    state.init();
    if (env(init, "LINTDRIVE_JUICEFS_BIN")) |binary| state.binary = binary;
    state.endpoint = env(init, "LINTDRIVE_METADATA_ENDPOINT");
    var path_buf: [std.fs.max_path_bytes]u8 = undefined;
    const mount_point = env(init, "LINTDRIVE_MOUNT_POINT") orelse if (builtin.os.tag == .windows)
        "L:"
    else if (env(init, "HOME")) |home|
        std.fmt.bufPrint(&path_buf, "{s}/LintDrive", .{home}) catch ""
    else
        "";
    state.mount_point.set(mount_point);
    state.window = app.newWindow(.{
        .title = "LintDrive",
        .width = 550,
        .height = 450,
        .min_width = 420,
        .min_height = 380,
        .theme = nanoui.ui.Theme.light,
        .should_close = .{ .ctx = &state, .func = shouldClose },
        .content = .{ .view = .init(&state, app_view.State.view) },
    }) catch return;
    app.run() catch return;
}
