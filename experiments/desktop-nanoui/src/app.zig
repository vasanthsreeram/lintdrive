//! The LintDrive window. It has three screens: connect this computer, wait
//! for the approval in the browser, and the drive. The app does every step
//! it can itself; the person only approves the device.
const std = @import("std");
const nanoui = @import("nanoui");
const ui = nanoui.ui;
const http = nanoui.http;
const portal = @import("portal.zig");

pub const paper: ui.Color = .hex(0xf6f5f1);
pub const ink: ui.Color = .hex(0x0b0b0a);
pub const ink3: ui.Color = .hex(0x66645d);
pub const rule: ui.Color = .hex(0xdedcd3);
pub const card: ui.Color = .hex(0xfffefb);
pub const yellow: ui.Color = .hex(0xf2c230);
const mark = @embedFile("assets/mark.svg");

pub const Screen = enum { welcome, pairing, drive };

pub const Row = struct {
    name_buf: [100]u8 = undefined,
    name_len: usize = 0,
    size: u64 = 0,

    pub fn name(r: *const Row) []const u8 {
        return r.name_buf[0..r.name_len];
    }

    pub fn init(file_name: []const u8, size: u64) Row {
        var r: Row = .{ .size = size, .name_len = @min(file_name.len, 100) };
        @memcpy(r.name_buf[0..r.name_len], file_name[0..r.name_len]);
        return r;
    }
};

const Upload = struct {
    arena: std.heap.ArenaAllocator,
    path: []const u8,
    name: []const u8,
    size: u64,
    sent: u64 = 0,
    /// Set for a file sent straight to storage in parts.
    id: []const u8 = "",
    part_bytes: u64 = 0,
    parts: []const []const u8 = &.{},
    next: usize = 0,
};

pub const State = struct {
    gpa: std.mem.Allocator = std.heap.c_allocator,
    io: ?std.Io = null,
    window: ?*nanoui.Window = null,
    origin: []const u8 = portal.default_origin,
    label: []const u8 = "This computer",
    /// Where the session is remembered between launches.
    session_path: ?[]const u8 = null,
    downloads: ?[]const u8 = null,

    screen: Screen = .welcome,
    working: bool = false,
    token_buf: [64]u8 = undefined,
    token_len: usize = 0,
    device_code: [64]u8 = undefined,
    device_code_len: usize = 0,
    code_buf: [16]u8 = undefined,
    code_len: usize = 0,
    interval_ms: u64 = 2000,
    /// Bumped to drop a wait for approval that was canceled.
    pairing_round: u32 = 0,

    rows: std.ArrayList(Row) = .empty,
    used: u64 = 0,
    limit: u64 = 0,
    queue: std.ArrayList([]u8) = .empty,
    upload: ?*Upload = null,
    saving: ?usize = null,
    notice_buf: [200]u8 = undefined,
    notice_len: usize = 0,
    notice_bad: bool = false,

    // Small helpers -----------------------------------------------------

    fn say(s: *State, bad: bool, comptime fmt: []const u8, args: anytype) void {
        const out = std.fmt.bufPrint(&s.notice_buf, fmt, args) catch s.notice_buf[0..0];
        s.notice_len = out.len;
        s.notice_bad = bad;
        if (s.window) |w| w.redraw();
    }

    fn token(s: *const State) []const u8 {
        return s.token_buf[0..s.token_len];
    }

    fn url(s: *State, buf: []u8, comptime fmt: []const u8, args: anytype) []const u8 {
        var w: std.Io.Writer = .fixed(buf);
        w.print("{s}", .{s.origin}) catch {};
        w.print(fmt, args) catch {};
        return w.buffered();
    }

    fn send(s: *State, method: []const u8, target: []const u8, body: []const u8, json: bool, comptime done: fn (*State, http.Response) void) void {
        var auth_buf: [80]u8 = undefined;
        var headers: [2]http.Header = undefined;
        var n: usize = 0;
        if (s.token_len > 0 and std.mem.startsWith(u8, target, s.origin)) {
            headers[n] = .{ .name = "Authorization", .value = std.fmt.bufPrint(&auth_buf, "Bearer {s}", .{s.token()}) catch "" };
            n += 1;
        }
        if (body.len > 0 or json) {
            headers[n] = .{ .name = "Content-Type", .value = if (json) "application/json" else "application/octet-stream" };
            n += 1;
        }
        http.fetch(s.gpa, .{ .url = target, .method = method, .headers = headers[0..n], .body = body, .timeout = 600 }, s, done);
    }

    // Connecting --------------------------------------------------------

    /// At launch: a remembered session goes straight to the drive.
    pub fn start(s: *State) void {
        const io = s.io orelse return;
        const path = s.session_path orelse return;
        var buf: [80]u8 = undefined;
        const saved = std.Io.Dir.cwd().readFile(io, path, &buf) catch return;
        const value = std.mem.trim(u8, saved, " \r\n");
        if (value.len != 64) return;
        @memcpy(s.token_buf[0..64], value);
        s.token_len = 64;
        s.screen = .drive;
        s.refresh();
    }

    pub fn connect(s: *State) void {
        if (s.working) return;
        s.working = true;
        s.say(false, "", .{});
        var u: [256]u8 = undefined;
        var body: [160]u8 = undefined;
        const json = std.fmt.bufPrint(&body, "{f}", .{std.json.fmt(.{ .label = s.label }, .{})}) catch return;
        s.send("POST", s.url(&u, "/api/device/start", .{}), json, true, paired);
    }

    fn paired(s: *State, r: http.Response) void {
        s.working = false;
        var arena: std.heap.ArenaAllocator = .init(s.gpa);
        defer arena.deinit();
        const p = (if (r.status == 200) portal.parse(portal.Pairing, arena.allocator(), r.body) else null) orelse
            return s.say(true, "{s}", .{if (r.status == 0) "Could not reach LintDrive. Check your connection." else "LintDrive could not start a connection. Try again."});
        if (p.device_code.len != 64 or p.user_code.len > s.code_buf.len) return s.say(true, "LintDrive sent an unexpected answer.", .{});
        @memcpy(s.device_code[0..64], p.device_code);
        s.device_code_len = 64;
        @memcpy(s.code_buf[0..p.user_code.len], p.user_code);
        s.code_len = p.user_code.len;
        s.interval_ms = std.math.clamp(p.interval, 1, 15) * 1000;
        s.screen = .pairing;
        s.pairing_round += 1;
        s.openApproval();
        s.waitForApproval();
        if (s.window) |w| w.redraw();
    }

    fn openApproval(s: *State) void {
        var u: [256]u8 = undefined;
        _ = nanoui.shell.openUrl(s.url(&u, "/manage#pair={s}", .{s.code_buf[0..s.code_len]}));
    }

    const Wait = struct { s: *State, round: u32 };

    fn waitForApproval(s: *State) void {
        const wait = s.gpa.create(Wait) catch return;
        wait.* = .{ .s = s, .round = s.pairing_round };
        nanoui.App.after(s.interval_ms, wait, askForToken);
    }

    fn askForToken(ctx: ?*anyopaque) callconv(.c) void {
        const wait: *Wait = @ptrCast(@alignCast(ctx.?));
        const s = wait.s;
        const current = wait.round == s.pairing_round and s.screen == .pairing;
        s.gpa.destroy(wait);
        if (!current) return;
        var u: [256]u8 = undefined;
        var body: [120]u8 = undefined;
        const json = std.fmt.bufPrint(&body, "{{\"device_code\":\"{s}\"}}", .{s.device_code[0..s.device_code_len]}) catch return;
        s.send("POST", s.url(&u, "/api/device/token", .{}), json, true, approved);
    }

    fn approved(s: *State, r: http.Response) void {
        if (s.screen != .pairing) return;
        if (r.status == 202 or r.status == 0) return s.waitForApproval();
        var arena: std.heap.ArenaAllocator = .init(s.gpa);
        defer arena.deinit();
        const t = (if (r.status == 200) portal.parse(portal.Token, arena.allocator(), r.body) else null) orelse {
            s.screen = .welcome;
            return s.say(true, "That code expired before it was approved. Connect again.", .{});
        };
        if (t.access_token.len != 64) return;
        @memcpy(s.token_buf[0..64], t.access_token);
        s.token_len = 64;
        s.remember();
        s.screen = .drive;
        s.say(false, "Connected.", .{});
        s.refresh();
    }

    fn remember(s: *State) void {
        const io = s.io orelse return;
        const path = s.session_path orelse return;
        if (std.fs.path.dirname(path)) |dir| std.Io.Dir.cwd().createDirPath(io, dir) catch {};
        // Only this account may read the session.
        std.Io.Dir.cwd().writeFile(io, .{ .sub_path = path, .data = s.token(), .flags = .{ .permissions = .fromMode(0o600) } }) catch {};
    }

    fn forget(s: *State) void {
        s.token_len = 0;
        s.rows.clearRetainingCapacity();
        s.screen = .welcome;
        const io = s.io orelse return;
        if (s.session_path) |path| std.Io.Dir.cwd().deleteFile(io, path) catch {};
    }

    pub fn cancelPairing(s: *State) void {
        s.pairing_round += 1;
        s.screen = .welcome;
        s.say(false, "", .{});
    }

    pub fn disconnect(s: *State) void {
        var u: [256]u8 = undefined;
        s.send("POST", s.url(&u, "/api/device/disconnect", .{}), "", false, ignored);
        s.forget();
        s.say(false, "This computer is disconnected.", .{});
    }

    fn ignored(_: *State, _: http.Response) void {}

    // The drive ---------------------------------------------------------

    pub fn refresh(s: *State) void {
        var u: [256]u8 = undefined;
        s.send("GET", s.url(&u, "/api/files/{s}", .{portal.store}), "", false, listed);
    }

    fn listed(s: *State, r: http.Response) void {
        if (r.status == 401) {
            s.forget();
            return s.say(true, "This computer was disconnected. Connect it again.", .{});
        }
        if (r.status != 200) return s.say(true, "{s}", .{if (r.status == 0) "Could not reach LintDrive. Check your connection." else "Could not read your drive just now."});
        var arena: std.heap.ArenaAllocator = .init(s.gpa);
        defer arena.deinit();
        const l = portal.parse(portal.Listing, arena.allocator(), r.body) orelse return;
        s.rows.clearRetainingCapacity();
        for (l.files.objects) |f| s.rows.append(s.gpa, .init(f.name, f.size_bytes)) catch break;
        s.used = l.quota.used_bytes;
        s.limit = l.quota.limit_bytes;
        if (s.window) |w| w.redraw();
        s.sendNext();
    }

    /// Adds files to send; they go one after another.
    pub fn add(s: *State, path: []const u8) void {
        const clean = std.mem.cutPrefix(u8, path, "file://") orelse path;
        const owned = s.gpa.dupe(u8, clean) catch return;
        s.queue.append(s.gpa, owned) catch return s.gpa.free(owned);
        s.sendNext();
    }

    fn sendNext(s: *State) void {
        // Files added before this computer is connected wait until it is.
        if (s.upload != null or s.queue.items.len == 0 or s.token_len == 0) return;
        const io = s.io orelse return;
        const path = s.queue.orderedRemove(0);
        defer s.gpa.free(path);
        const up = s.gpa.create(Upload) catch return;
        up.* = .{ .arena = .init(s.gpa), .path = "", .name = "", .size = 0 };
        const a = up.arena.allocator();
        var name_buf: [100]u8 = undefined;
        up.path = a.dupe(u8, path) catch "";
        up.name = a.dupe(u8, portal.objectName(&name_buf, path)) catch "";
        const file = std.Io.Dir.cwd().openFile(io, path, .{}) catch return s.failed(up, "Could not read that file.");
        defer file.close(io);
        up.size = file.length(io) catch return s.failed(up, "Could not read that file.");
        if (up.size == 0) return s.failed(up, "That file is empty.");
        s.upload = up;
        s.say(false, "", .{});
        var u: [512]u8 = undefined;
        if (up.size > portal.single_request_bytes) {
            const body = std.fmt.allocPrint(a, "{{\"name\":\"{s}\",\"size_bytes\":{d}}}", .{ up.name, up.size }) catch return;
            return s.send("POST", s.url(&u, "/api/uploads/{s}", .{portal.store}), body, true, planned);
        }
        const bytes = a.alloc(u8, up.size) catch return s.failed(up, "Not enough memory for that file.");
        _ = file.readPositionalAll(io, bytes, 0) catch return s.failed(up, "Could not read that file.");
        s.send("PUT", s.url(&u, "/api/storage/{s}/{s}", .{ portal.store, up.name }), bytes, false, stored);
    }

    fn failed(s: *State, up: *Upload, why: []const u8) void {
        s.say(true, "{s}: {s}", .{ up.name, why });
        s.finish(up);
    }

    fn finish(s: *State, up: *Upload) void {
        if (s.upload == up) s.upload = null;
        up.arena.deinit();
        s.gpa.destroy(up);
        s.refresh();
        s.sendNext();
    }

    fn reason(status: u16) []const u8 {
        return switch (status) {
            0 => "the connection dropped.",
            409 => "a file with this name is already in your drive.",
            413 => "it is larger than one file may be.",
            507 => "there is not enough space left.",
            401 => "this computer was disconnected.",
            else => "LintDrive could not take it. Try again.",
        };
    }

    fn stored(s: *State, r: http.Response) void {
        const up = s.upload orelse return;
        if (r.status != 201) return s.failed(up, reason(r.status));
        s.say(false, "Added {s}.", .{up.name});
        s.finish(up);
    }

    fn planned(s: *State, r: http.Response) void {
        const up = s.upload orelse return;
        const plan = (if (r.status == 200) portal.parse(portal.DirectUpload, up.arena.allocator(), r.body) else null) orelse
            return s.failed(up, reason(r.status));
        if (plan.part_bytes == 0 or plan.parts.len != std.math.divCeil(u64, up.size, plan.part_bytes) catch 0)
            return s.failed(up, reason(500));
        up.id = plan.id;
        up.part_bytes = plan.part_bytes;
        up.parts = plan.parts;
        s.sendPart();
    }

    fn sendPart(s: *State) void {
        const up = s.upload orelse return;
        const io = s.io orelse return;
        var u: [512]u8 = undefined;
        if (up.next == up.parts.len)
            return s.send("POST", s.url(&u, "/api/uploads/{s}/{s}/complete", .{ portal.store, up.id }), "", false, completed);
        const offset = up.next * up.part_bytes;
        const len: usize = @intCast(@min(up.part_bytes, up.size - offset));
        const bytes = s.gpa.alloc(u8, len) catch return s.abandon(up, 0);
        const file = std.Io.Dir.cwd().openFile(io, up.path, .{}) catch {
            s.gpa.free(bytes);
            return s.abandon(up, 0);
        };
        defer file.close(io);
        const job = s.gpa.create(Part) catch null;
        if (job == null or (file.readPositionalAll(io, bytes, offset) catch 0) != len) {
            s.gpa.free(bytes);
            if (job) |j| s.gpa.destroy(j);
            return s.abandon(up, 0);
        }
        job.?.* = .{ .s = s, .up = up, .io = io, .link = up.parts[up.next], .bytes = bytes };
        const sender = std.Thread.spawn(.{}, Part.put, .{job.?}) catch {
            s.gpa.free(bytes);
            s.gpa.destroy(job.?);
            return s.abandon(up, 0);
        };
        sender.detach();
    }

    /// One part on its way to storage. nanoui's client only sends GET and
    /// POST to a server without HTTP/2, which the storage endpoint is, so a
    /// part goes through std's client on a thread of its own.
    const Part = struct {
        s: *State,
        up: *Upload,
        io: std.Io,
        link: []const u8,
        bytes: []u8,
        status: u16 = 0,

        fn put(job: *Part) void {
            var client: std.http.Client = .{ .allocator = job.s.gpa, .io = job.io };
            defer client.deinit();
            // The link carries its own authorization and takes exactly these bytes.
            if (client.fetch(.{ .location = .{ .url = job.link }, .method = .PUT, .payload = job.bytes })) |answer| {
                job.status = @backingInt(answer.status);
            } else |_| {}
            _ = nanoui.App.onMain(job, sent);
        }

        fn sent(ctx: ?*anyopaque) callconv(.c) void {
            const job: *Part = @ptrCast(@alignCast(ctx.?));
            const s = job.s;
            const current = s.upload == job.up;
            const status = job.status;
            s.gpa.free(job.bytes);
            s.gpa.destroy(job);
            if (current) s.partSent(status);
        }
    };

    fn partSent(s: *State, status: u16) void {
        const up = s.upload orelse return;
        if (status != 200) return s.abandon(up, status);
        up.sent = @min(up.size, up.sent + up.part_bytes);
        up.next += 1;
        if (s.window) |w| w.redraw();
        s.sendPart();
    }

    fn completed(s: *State, r: http.Response) void {
        const up = s.upload orelse return;
        if (r.status != 201) return s.abandon(up, r.status);
        s.say(false, "Added {s}.", .{up.name});
        s.finish(up);
    }

    /// Frees the space a large upload reserved, then reports why it stopped.
    fn abandon(s: *State, up: *Upload, status: u16) void {
        var u: [512]u8 = undefined;
        s.send("DELETE", s.url(&u, "/api/uploads/{s}/{s}", .{ portal.store, up.id }), "", false, ignored);
        s.failed(up, reason(status));
    }

    pub fn save(s: *State, index: usize) void {
        if (s.saving != null or index >= s.rows.items.len) return;
        s.saving = index;
        var u: [512]u8 = undefined;
        s.send("GET", s.url(&u, "/api/storage/{s}/{s}", .{ portal.store, s.rows.items[index].name() }), "", false, fetched);
    }

    fn fetched(s: *State, r: http.Response) void {
        const index = s.saving orelse return;
        s.saving = null;
        if (index >= s.rows.items.len) return;
        const name = s.rows.items[index].name();
        if (r.status != 200) return s.say(true, "Could not save {s}. Try again.", .{name});
        const io = s.io orelse return;
        const dir = s.downloads orelse return s.say(true, "There is no Downloads folder to save into.", .{});
        std.Io.Dir.cwd().createDirPath(io, dir) catch {};
        var buf: [std.fs.max_path_bytes]u8 = undefined;
        // Never replace a file already in Downloads: add a number instead.
        var n: u32 = 0;
        while (n < 100) : (n += 1) {
            const target = (if (n == 0) std.fmt.bufPrint(&buf, "{s}/{s}", .{ dir, name }) else std.fmt.bufPrint(&buf, "{s}/{d}-{s}", .{ dir, n, name })) catch return;
            std.Io.Dir.cwd().writeFile(io, .{ .sub_path = target, .data = r.body, .flags = .{ .exclusive = true } }) catch |e| {
                if (e == error.PathAlreadyExists) continue;
                return s.say(true, "Could not write {s} to Downloads.", .{name});
            };
            return s.say(false, "Saved {s} to Downloads.", .{std.fs.path.basename(target)});
        }
    }

    fn choose(s: *State) void {
        const paths = (nanoui.dialog.open(s.gpa, .{ .title = "Add files to your drive", .button = "Add", .multiple = true }) catch null) orelse return;
        defer nanoui.dialog.freePaths(s.gpa, paths);
        for (paths) |p| s.add(p);
    }

    // View --------------------------------------------------------------

    pub fn view(s: *State, c: *ui.Context) void {
        const root = ui.div(c).column().sizeFull().bg(paper);
        defer root.end();
        switch (s.screen) {
            .welcome => s.welcome(c),
            .pairing => s.pairing(c),
            .drive => s.drive(c),
        }
    }

    fn notice(s: *State, c: *ui.Context) void {
        if (s.notice_len == 0) return;
        ui.text(c, s.notice_buf[0..s.notice_len], .{ .size = 13, .color = if (s.notice_bad) c.theme.danger else ink3, .wrap = true });
    }

    fn lockup(c: *ui.Context) void {
        const foot = ui.div(c).row().wFull().justifyCenter().pb(20);
        defer foot.end();
        ui.richText(c, "lintlabs", &.{.{ .start = 0, .end = 4, .weight = .semibold }}, .{ .size = 13, .color = ink3 });
    }

    fn welcome(s: *State, c: *ui.Context) void {
        {
            const col = ui.div(c).column().grow().wFull().center().px(40);
            defer col.end();
            _ = ui.svg(c, .{ .key = "mark", .bytes = mark, .size = 64 });
            ui.div(c).h(20).end();
            ui.text(c, "LintDrive", .{ .size = 30, .weight = .semibold, .color = ink, .tracking = -0.6 });
            ui.div(c).h(6).end();
            ui.text(c, "One drive for you and your agents.", .{ .size = 15, .color = ink3 });
            ui.div(c).h(30).end();
            if (ui.button(c, if (s.working) "Connecting…" else "Connect this computer", .{ .variant = .primary, .size = 15, .width = .{ .px = 264 }, .disabled = s.working }).clicked) s.connect();
            ui.div(c).h(14).end();
            ui.text(c, "Your browser opens so you can approve it.", .{ .size = 13, .color = ink3 });
            ui.text(c, "Nothing else to set up.", .{ .size = 13, .color = ink3 });
            ui.div(c).h(14).end();
            s.notice(c);
        }
        lockup(c);
    }

    fn pairing(s: *State, c: *ui.Context) void {
        {
            const col = ui.div(c).column().grow().wFull().center().px(40);
            defer col.end();
            _ = ui.svg(c, .{ .key = "mark", .bytes = mark, .size = 40 });
            ui.div(c).h(18).end();
            ui.text(c, "Approve in your browser", .{ .size = 22, .weight = .semibold, .color = ink, .tracking = -0.3 });
            ui.div(c).h(6).end();
            ui.text(c, "Check that the page shows this code.", .{ .size = 14, .color = ink3 });
            ui.div(c).h(22).end();
            {
                const code = ui.div(c).bg(card).border(rule).borderW(1).rounded(12).px(26).py(14);
                defer code.end();
                ui.text(c, s.code_buf[0..s.code_len], .{ .size = 30, .mono = true, .color = ink, .tracking = 2 });
            }
            ui.div(c).h(22).end();
            ui.text(c, "Waiting for your approval…", .{ .size = 13, .color = ink3 });
            ui.div(c).h(18).end();
            const row = ui.div(c).row().gap(8);
            defer row.end();
            if (ui.button(c, "Open the page again", .{}).clicked) s.openApproval();
            if (ui.button(c, "Cancel", .{ .variant = .ghost }).clicked) s.cancelPairing();
        }
        lockup(c);
    }

    fn drive(s: *State, c: *ui.Context) void {
        var a: [32]u8 = undefined;
        var b: [32]u8 = undefined;
        {
            const bar = ui.div(c).row().wFull().itemsCenter().justifyBetween().px(22).pt(18).pb(14);
            defer bar.end();
            {
                const name = ui.div(c).row().itemsCenter().gap(9);
                defer name.end();
                _ = ui.svg(c, .{ .key = "mark", .bytes = mark, .size = 24 });
                ui.text(c, "LintDrive", .{ .size = 17, .weight = .semibold, .color = ink, .tracking = -0.2 });
            }
            if (ui.button(c, "Disconnect", .{ .variant = .ghost, .size = 13 }).clicked) s.disconnect();
        }
        const body = ui.div(c).column().grow().wFull().px(22).pb(18).gap(14);
        defer body.end();
        if (s.limit > 0) {
            const usage = ui.div(c).column().wFull().gap(7);
            defer usage.end();
            ui.text(c, c.print("{s} of {s} used", .{ portal.formatBytes(&a, s.used), portal.formatBytes(&b, s.limit) }), .{ .size = 13, .color = ink3, .tabular = true });
            ui.progress(c, @as(f32, @floatFromInt(s.used)) / @as(f32, @floatFromInt(s.limit)), .fill);
        }
        {
            const zone = ui.div(c).column().wFull().center().gap(10).py(22).bg(card).border(rule).borderW(1).dashed().rounded(14);
            defer zone.end();
            c.acceptDrop(zone.index);
            if (c.dropAt(zone.index)) |d| for (d.urls) |file| s.add(file);
            if (s.upload) |up| {
                ui.text(c, c.print("Adding {s}", .{up.name}), .{ .size = 14, .weight = .medium, .color = ink, .truncate = .middle });
                if (up.parts.len > 0) {
                    ui.progress(c, @as(f32, @floatFromInt(up.sent)) / @as(f32, @floatFromInt(up.size)), .{ .px = 220 });
                } else ui.text(c, portal.formatBytes(&a, up.size), .{ .size = 13, .color = ink3 });
                if (s.queue.items.len > 0) ui.text(c, c.print("{d} more waiting", .{s.queue.items.len}), .{ .size = 12, .color = ink3 });
            } else {
                ui.text(c, "Drop files here", .{ .size = 15, .weight = .medium, .color = ink });
                if (ui.button(c, "Choose files", .{ .size = 13 }).clicked) s.choose();
            }
        }
        s.notice(c);
        {
            const head = ui.div(c).row().wFull().justifyBetween().itemsCenter();
            defer head.end();
            ui.text(c, "Files", .{ .size = 13, .weight = .semibold, .color = ink });
            if (s.rows.items.len > 0) ui.text(c, c.print("{d}", .{s.rows.items.len}), .{ .size = 13, .color = ink3, .tabular = true });
        }
        const list = ui.div(c).column().grow().wFull().scrollY().bg(card).border(rule).borderW(1).rounded(14);
        defer list.end();
        if (s.rows.items.len == 0) {
            const empty = ui.div(c).column().wFull().center().py(34);
            defer empty.end();
            ui.text(c, "Nothing here yet.", .{ .size = 14, .color = ink3 });
            return;
        }
        for (s.rows.items, 0..) |*row, i| {
            ui.keyInt(c, i);
            if (i > 0) ui.div(c).wFull().h(1).bg(rule).end();
            const line = ui.div(c).row().wFull().itemsCenter().gap(10).px(14).py(9);
            defer line.end();
            {
                const name = ui.div(c).column().grow().minW(0);
                defer name.end();
                ui.text(c, row.name(), .{ .size = 14, .color = ink, .truncate = .middle });
                ui.text(c, portal.formatBytes(&a, row.size), .{ .size = 12, .color = ink3, .tabular = true });
            }
            const busy = s.saving == i;
            if (ui.button(c, if (busy) "Saving…" else "Save", .{ .size = 13, .disabled = s.saving != null }).clicked) s.save(i);
        }
    }
};
