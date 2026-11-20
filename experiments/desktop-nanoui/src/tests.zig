//! The view, driven by ui.Tester: rendered offscreen, clicked by its text.
const std = @import("std");
const nanoui = @import("nanoui");
const ui = nanoui.ui;
const app_view = @import("app.zig");

test {
    _ = @import("portal.zig");
}

fn tester(t: *ui.Tester, state: *app_view.State) !void {
    try t.init(std.testing.allocator, .init(state, app_view.State.view), .{ .width = 440, .height = 620 });
    t.settle(0.2);
}

test "a new install offers one thing: connect this computer" {
    var state: app_view.State = .{};
    var t: ui.Tester = undefined;
    try tester(&t, &state);
    defer t.deinit();
    try std.testing.expect(t.hasText("Connect this computer"));
    try std.testing.expect(t.hasText("Nothing else to set up."));
    try std.testing.expect(!t.hasText("JuiceFS"));
}

test "waiting for approval shows the code and can be canceled" {
    var state: app_view.State = .{ .screen = .pairing, .code_len = 9 };
    @memcpy(state.code_buf[0..9], "4F2A-9C1D");
    var t: ui.Tester = undefined;
    try tester(&t, &state);
    defer t.deinit();
    try std.testing.expect(t.hasText("4F2A-9C1D"));
    try t.clickText("Cancel");
    t.settle(0.2);
    try std.testing.expectEqual(app_view.Screen.welcome, state.screen);
}

test "the drive lists files with their sizes and the space used" {
    var state: app_view.State = .{ .screen = .drive, .used = 1_500_000_000, .limit = 20_000_000_000 };
    defer state.rows.deinit(state.gpa);
    try state.rows.append(state.gpa, .init("brief.md", 4_200));
    try state.rows.append(state.gpa, .init("model-weights.gguf", 4_100_000_000));
    var t: ui.Tester = undefined;
    try tester(&t, &state);
    defer t.deinit();
    try std.testing.expect(t.hasText("1.5 GB of 20.0 GB used"));
    try std.testing.expect(t.hasText("model-weights.gguf"));
    try std.testing.expect(t.hasText("4.1 GB"));
    try std.testing.expect(t.hasText("Drop files here"));
}
