//! The LintDrive window: one card to mount, unmount and open the drive.
//! The view is a function of the state; commands that wait on JuiceFS run
//! on a thread and report back to the main thread.
const std = @import("std");
const builtin = @import("builtin");
const nanoui = @import("nanoui");
const ui = nanoui.ui;
const drive = @import("drive.zig");

const ink: ui.Color = .hex(0x171718);
const gray: ui.Color = .hex(0x5b5b61);
const line: ui.Color = .hex(0xdcdce1);
const paper: ui.Color = .hex(0xf7f7f9);
const poll_ms = 350;

pub const Phase = enum {
    idle,
    busy,
    starting,
    mounted,
    stopping,

    fn label(p: Phase) []const u8 {
        return switch (p) {
            .idle => "Disconnected",
            .busy => "Working",
            .starting => "Connecting",
            .mounted => "Mounted",
            .stopping => "Disconnecting",
        };
    }
};

const Command = enum { check, unmount };

pub const State = struct {
    gpa: std.mem.Allocator = std.heap.c_allocator,
    io: ?std.Io = null,
    window: ?*nanoui.Window = null,
    app: ?*nanoui.App = null,
    binary: []const u8 = "juicefs",
    endpoint: ?[]const u8 = null,
    mount_point: ui.TextBuffer = .{},
    cache: drive.Cache = .{},
    phase: Phase = .idle,
    notice_buf: [256]u8 = undefined,
    notice_len: usize = 0,
    /// The folder the running JuiceFS serves, while one runs.
    active: ?[]u8 = null,
    child: ?std.process.Child = null,
    child_pid: ?std.process.Child.Id = null,
    /// What the phase returns to when a command finishes.
    resume_phase: Phase = .idle,
    close_after_unmount: bool = false,
    polling: bool = false,

    pub fn init(s: *State) void {
        s.say("Check JuiceFS before connecting a drive.", .{});
    }

    fn say(s: *State, comptime fmt: []const u8, args: anytype) void {
        const out = std.fmt.bufPrint(&s.notice_buf, fmt, args) catch s.notice_buf[0..0];
        s.notice_len = out.len;
    }

    fn notice(s: *const State) []const u8 {
        return s.notice_buf[0..s.notice_len];
    }

    fn redraw(s: *State) void {
        if (s.window) |w| w.redraw();
    }

    // Commands ----------------------------------------------------------

    fn mount(s: *State) void {
        const io = s.io orelse return;
        const endpoint = s.endpoint orelse return s.say("Set LINTDRIVE_METADATA_ENDPOINT before launching.", .{});
        const path = std.mem.trim(u8, s.mount_point.text(), " ");
        const child = drive.mount(io, s.binary, endpoint, path, s.cache) catch |e| return s.say("{s}", .{drive.message(e)});
        s.active = s.gpa.dupe(u8, path) catch null;
        s.child = child;
        s.child_pid = child.id;
        s.phase = .starting;
        s.say("Waiting for the shared folder to become available…", .{});
        const waiter = std.Thread.spawn(.{}, waitForExit, .{s}) catch return;
        waiter.detach();
        s.poll();
    }

    /// Blocks on its own thread until JuiceFS exits, then tells the view.
    fn waitForExit(s: *State) void {
        if (s.child) |*child| _ = child.wait(s.io.?) catch {};
        _ = nanoui.App.onMain(s, exited);
    }

    fn exited(ctx: ?*anyopaque) callconv(.c) void {
        const s: *State = @ptrCast(@alignCast(ctx.?));
        if (s.phase == .stopping or s.resume_phase == .stopping) {
            s.say("The drive is disconnected.", .{});
        } else {
            s.say("JuiceFS exited. {s}", .{drive.mountHelp()});
        }
        if (s.active) |a| s.gpa.free(a);
        s.active = null;
        s.child = null;
        s.child_pid = null;
        s.resume_phase = .idle;
        if (s.phase != .busy) s.phase = .idle;
        s.redraw();
        if (s.close_after_unmount and s.phase == .idle) if (s.app) |a| a.quit();
    }

    /// Looks for the mounted volume while it starts; nothing runs otherwise.
    fn poll(s: *State) void {
        if (s.polling) return;
        s.polling = true;
        nanoui.App.after(poll_ms, s, tick);
    }

    fn tick(ctx: ?*anyopaque) callconv(.c) void {
        const s: *State = @ptrCast(@alignCast(ctx.?));
        s.polling = false;
        if (s.phase != .starting) return;
        if (drive.isMounted(s.io.?, s.active orelse return)) {
            s.phase = .mounted;
            s.say("The drive is mounted and ready to open.", .{});
            s.redraw();
        } else s.poll();
    }

    fn run(s: *State, command: Command, pending: []const u8) void {
        s.resume_phase = s.phase;
        s.phase = .busy;
        s.say("{s}", .{pending});
        const worker = std.Thread.spawn(.{}, work, .{ s, command }) catch {
            s.phase = s.resume_phase;
            return s.say("Could not start the command.", .{});
        };
        worker.detach();
    }

    const Done = struct { s: *State, command: Command, text: [200]u8 = undefined, len: usize = 0, ok: bool = false };

    fn work(s: *State, command: Command) void {
        const done = s.gpa.create(Done) catch return;
        done.* = .{ .s = s, .command = command };
        const io = s.io.?;
        var text: []const u8 = "";
        switch (command) {
            .check => if (drive.probe(s.gpa, io, s.binary)) |version| {
                defer s.gpa.free(version);
                text = std.fmt.bufPrint(&done.text, "Found {s}.", .{version}) catch "";
                done.ok = true;
            } else |e| {
                text = std.fmt.bufPrint(&done.text, "{s}", .{drive.message(e)}) catch "";
            },
            .unmount => if (drive.unmount(s.gpa, io, s.binary, s.active orelse "")) |_| {
                text = std.fmt.bufPrint(&done.text, "Waiting for JuiceFS to exit…", .{}) catch "";
                done.ok = true;
            } else |e| {
                text = std.fmt.bufPrint(&done.text, "{s}", .{drive.message(e)}) catch "";
            },
        }
        done.len = text.len;
        _ = nanoui.App.onMain(done, finished);
    }

    fn finished(ctx: ?*anyopaque) callconv(.c) void {
        const done: *Done = @ptrCast(@alignCast(ctx.?));
        const s = done.s;
        defer s.gpa.destroy(done);
        s.say("{s}", .{done.text[0..done.len]});
        if (s.active == null) {
            // JuiceFS already left while the command ran.
            s.phase = .idle;
            if (done.command == .unmount) s.say("The drive is disconnected.", .{});
        } else if (done.command == .unmount and done.ok) {
            s.phase = .stopping;
        } else s.phase = s.resume_phase;
        s.resume_phase = .idle;
        s.redraw();
        if (s.close_after_unmount and s.phase == .idle) if (s.app) |a| a.quit();
    }

    fn disconnect(s: *State) void {
        if (s.phase == .mounted) return s.run(.unmount, "Disconnecting drive…");
        // Still starting: the JuiceFS supervisor forwards SIGTERM to the mount.
        if (builtin.os.tag != .windows) {
            if (s.child_pid) |pid| std.posix.kill(pid, .TERM) catch {};
        }
        s.phase = .stopping;
        s.say("Waiting for JuiceFS to exit…", .{});
    }

    fn open(s: *State) void {
        const ok = drive.openFolder(s.io orelse return, s.active orelse return);
        s.say("{s}", .{if (ok) "Opening the mounted folder in the file manager." else "Could not open the file manager."});
    }

    /// The window's close button: a running drive is disconnected first.
    pub fn shouldClose(s: *State) bool {
        switch (s.phase) {
            .idle => return true,
            .busy, .stopping => s.close_after_unmount = s.close_after_unmount or s.phase == .stopping,
            .starting, .mounted => {
                s.close_after_unmount = true;
                s.disconnect();
                s.redraw();
            },
        }
        return false;
    }

    // View --------------------------------------------------------------

    pub fn view(s: *State, c: *ui.Context) void {
        const root = ui.div(c).column().sizeFull().bg(paper).p(24).scrollY();
        defer root.end();
        ui.text(c, "LintDrive", .{ .size = 28, .weight = .bold, .color = ink });
        ui.div(c).h(16).end();
        s.card(c);
        ui.div(c).h(12).end();
        ui.text(c, s.notice(), .{ .size = 13, .color = gray });
    }

    fn card(s: *State, c: *ui.Context) void {
        const idle = s.phase == .idle;
        const box = ui.div(c).column().wFull().bg(.hex(0xffffff)).border(line).borderW(1).rounded(14).p(17);
        defer box.end();
        {
            const head = ui.div(c).row().wFull().justifyBetween().itemsCenter();
            defer head.end();
            ui.text(c, "Drive connection", .{ .size = 18, .weight = .bold, .color = ink });
            ui.text(c, s.phase.label(), .{ .size = 12, .color = gray });
        }
        ui.div(c).h(11).end();
        ui.text(c, "Metadata connection", .{ .weight = .bold, .color = ink });
        ui.text(c, if (s.endpoint != null) "Endpoint supplied by the launch environment." else "Set LINTDRIVE_METADATA_ENDPOINT before launching.", .{ .size = 13, .color = gray });
        ui.div(c).h(13).end();

        ui.text(c, "Mount location", .{ .weight = .bold, .color = ink });
        ui.div(c).h(4).end();
        if (idle) {
            _ = ui.textField(c, &s.mount_point, .{
                .placeholder = if (builtin.os.tag == .windows) "An available drive letter, such as L:" else "An absolute folder path",
                .width = .fill,
                .color = ink,
            });
        } else {
            const shown = ui.div(c).wFull().border(line).borderW(1).rounded(7).px(9).py(7);
            defer shown.end();
            ui.text(c, s.mount_point.text(), .{ .color = gray });
        }
        ui.div(c).h(15).end();

        s.option(c, idle, "Cache repeated file opens", &s.cache.file_opens, "On by default. Another device's edit can take up to a second to appear.");
        if (builtin.os.tag == .linux) {
            s.option(c, idle, "Cache directory listings", &s.cache.directory_listings, "On by default. A new file from another device appears within about a second.");
            if (!s.cache.directory_listings or !s.cache.file_opens)
                ui.text(c, "Without caching, every listing and open asks the server first.", .{ .size = 12, .color = gray });
        }
        s.option(c, idle, "Finish uploads in the background", &s.cache.background_uploads, "Saves return sooner. A file still uploading is lost if this computer fails first.");
        ui.div(c).h(12).end();

        const actions = ui.div(c).row().gap(8);
        defer actions.end();
        if (idle) {
            const can_mount = s.endpoint != null and std.mem.trim(u8, s.mount_point.text(), " ").len > 0;
            if (ui.button(c, "Mount drive", .{ .variant = .primary, .disabled = !can_mount }).clicked) s.mount();
            if (ui.button(c, "Check JuiceFS", .{}).clicked) s.run(.check, "Checking JuiceFS…");
        } else {
            const can_disconnect = s.phase == .starting or s.phase == .mounted;
            if (ui.button(c, "Unmount", .{ .variant = .primary, .disabled = !can_disconnect }).clicked) s.disconnect();
            if (ui.button(c, "Open folder", .{ .disabled = s.phase != .mounted }).clicked) s.open();
        }
    }

    fn option(_: *State, c: *ui.Context, enabled: bool, title: []const u8, value: *bool, help: []const u8) void {
        const row = ui.div(c).row().py(3).opacity(if (enabled) 1 else 0.5).tooltip(help, .{});
        defer row.end();
        // A drive that is running keeps the options it started with.
        var shown = value.*;
        _ = ui.checkbox(c, title, if (enabled) value else &shown);
    }
};
