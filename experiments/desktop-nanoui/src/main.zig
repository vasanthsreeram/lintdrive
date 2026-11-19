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

pub fn main(init: nanoui.Init) void {
    for ([_][]const u8{ @embedFile("assets/Geist-Regular.ttf"), @embedFile("assets/Geist-Medium.ttf"), @embedFile("assets/Geist-SemiBold.ttf"), @embedFile("assets/GeistMono-Regular.ttf") }) |font|
        _ = nanoui.ui.registerFont(font);
    const app = nanoui.App.create(init, .{ .name = "LintDrive" }) catch return;
    defer app.destroy();
    const gpa = std.heap.c_allocator;
    var state: app_view.State = .{ .io = app.io };
    if (env(init, "LINTDRIVE_PORTAL_URL")) |origin| state.origin = std.mem.trimEnd(u8, origin, "/");
    if (env(init, "HOSTNAME") orelse env(init, "COMPUTERNAME")) |name| state.label = name;
    const home = env(init, if (builtin.os.tag == .windows) "USERPROFILE" else "HOME");
    if (env(init, "XDG_CONFIG_HOME")) |dir| {
        state.session_path = std.fmt.allocPrint(gpa, "{s}/lintdrive/session", .{dir}) catch null;
    } else if (home) |dir| {
        state.session_path = std.fmt.allocPrint(gpa, "{s}/.config/lintdrive/session", .{dir}) catch null;
    }
    if (home) |dir| state.downloads = std.fmt.allocPrint(gpa, "{s}/Downloads", .{dir}) catch null;

    var theme = nanoui.ui.Theme.light;
    theme.background = app_view.paper;
    theme.surface = app_view.card;
    theme.text = app_view.ink;
    theme.muted = app_view.ink3;
    theme.border = app_view.rule;
    theme.accent = app_view.ink;
    theme.accent_hover = .hex(0x2a2a27);
    theme.accent_text = app_view.paper;
    theme.track = app_view.rule;
    theme.font = "Geist";
    theme.mono_font = "Geist Mono";
    state.window = app.newWindow(.{
        .title = "LintDrive",
        .width = 440,
        .height = 620,
        .min_width = 380,
        .min_height = 520,
        .theme = theme,
        .content = .{ .view = .init(&state, app_view.State.view) },
    }) catch return;
    // Files named on the command line are added to the drive: a script or an
    // agent can hand them over without touching the window.
    const args = if (@hasField(nanoui.Init, "minimal")) init.minimal.args else init.args;
    if (args.toSlice(gpa)) |all| {
        for (all[@min(1, all.len)..]) |arg| if (!std.mem.startsWith(u8, arg, "--")) state.add(arg);
    } else |_| {}
    state.start();
    app.run() catch return;
}
