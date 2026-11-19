//! The view, driven by ui.Tester: rendered offscreen, clicked by its text.
const std = @import("std");
const nanoui = @import("nanoui");
const ui = nanoui.ui;
const app_view = @import("app.zig");

test {
    _ = @import("drive.zig");
}

test "without an endpoint the drive cannot be mounted, and options toggle" {
    var state: app_view.State = .{};
    state.init();
    state.mount_point.set("/tmp/LintDrive");
    var t: ui.Tester = undefined;
    try t.init(std.testing.allocator, .init(&state, app_view.State.view), .{ .width = 550, .height = 450 });
    defer t.deinit();
    t.settle(0.2);
    try std.testing.expect(t.hasText("Disconnected"));
    try std.testing.expect(t.hasText("Set LINTDRIVE_METADATA_ENDPOINT before launching."));
    try t.clickText("Mount drive");
    t.settle(0.2);
    try std.testing.expectEqual(app_view.Phase.idle, state.phase);
    try t.clickText("Finish uploads in the background");
    t.settle(0.2);
    try std.testing.expect(state.cache.background_uploads);
    try t.clickText("Cache repeated file opens");
    t.settle(0.2);
    try std.testing.expect(t.hasText("Without caching, every listing and open asks the server first."));
}
