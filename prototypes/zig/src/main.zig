const std = @import("std");
const nanoui = @import("nanoui");
const ui = nanoui.ui;
const drive_module = @import("drive.zig");
const Cache = drive_module.Cache;
const Drive = drive_module.Drive;

pub const panic = nanoui.panic;
pub const std_options = nanoui.std_options;
pub const std_options_debug_threaded_io = std.Io.Threaded.global_single_threaded;

const Action = enum { inspect, mount, unmount, open };
const Outcome = enum(u8) { running, idle, mounted, opened, missing_config, invalid_config, bad_path, occupied, failed };

const View = struct {
    drive: Drive,
    folder: ui.TextBuffer = .{},
    cache: Cache = .{},
    mounted: bool = false,
    action: Action = .inspect,
    worker: ?std.Thread = null,
    outcome: std.atomic.Value(Outcome) = .init(.idle),
    status: []const u8 = "Choose an empty folder to mount your drive.",

    fn render(self: *View, frame: *ui.Context) void {
        self.update(frame);
        const working = self.worker != null;
        const root = ui.div(frame).column().sizeFull().p(28).gap(16).bg(frame.theme.background);
        defer root.end();
        ui.text(frame, "LintDrive", .{ .size = 28, .weight = .bold });
        ui.text(frame, "Connect your shared drive to this computer.", .{ .size = 14, .color = frame.theme.muted });

        {
            const card = ui.div(frame).column().wFull().p(19).gap(11).rounded(14).bg(frame.theme.surface).border(frame.theme.border);
            defer card.end();
            ui.text(frame, "Mount folder", .{ .size = 15, .weight = .bold });
            if (working or self.mounted) {
                ui.text(frame, self.folder.text(), .{ .size = 14, .color = frame.theme.muted });
            } else {
                if (ui.textField(frame, &self.folder, .{ .placeholder = "Absolute folder path", .width = .fill }).submitted)
                    self.start(.inspect);
            }
            if (!working and !self.mounted) {
                if (Cache.supports_directory_listings) _ = ui.checkbox(frame, "Cache folder listings", &self.cache.directory_listings);
                _ = ui.checkbox(frame, "Cache file opens", &self.cache.file_opens);
            }
            const warning: ui.TextStyle = .{ .size = 12, .color = frame.theme.muted };
            if (self.cache.directory_listings)
                ui.text(frame, "Other devices’ changes may need a reconnect to appear in listings.", warning);
            if (self.cache.file_opens)
                ui.text(frame, "Recently opened files may briefly show an older edit.", warning);
        }

        {
            const row = ui.div(frame).row().gap(9);
            defer row.end();
            if (self.mounted) {
                if (ui.button(frame, "Open folder", .{ .variant = .primary, .disabled = working }).clicked) self.start(.open);
                if (ui.button(frame, "Disconnect", .{ .disabled = working }).clicked) self.start(.unmount);
            } else if (ui.button(frame, "Connect", .{ .variant = .primary, .disabled = working or self.folder.text().len == 0 }).clicked) {
                self.start(.mount);
            }
        }
        ui.text(frame, self.status, .{ .size = 13, .color = frame.theme.muted });
    }

    fn update(self: *View, frame: *ui.Context) void {
        const worker = self.worker orelse return;
        const outcome = self.outcome.load(.acquire);
        if (outcome == .running) {
            frame.frameIn(0.05);
            return;
        }
        worker.join();
        self.worker = null;
        self.status = switch (outcome) {
            .running => unreachable,
            .idle => "The drive is disconnected.",
            .mounted => "Connected. You can open the drive in your file manager.",
            .opened => "Opened the mount in your file manager.",
            .missing_config => "Set LINTDRIVE_METADATA_ENDPOINT before launching.",
            .invalid_config => "Use a Postgres endpoint without credentials or an absolute SQLite path.",
            .bad_path => "Choose an absolute folder path.",
            .occupied => "Choose an empty folder.",
            .failed => switch (self.action) {
                .inspect, .mount => "Could not connect. Check your JuiceFS binary and mount setup.",
                .unmount => "Could not disconnect the drive.",
                .open => "Could not open the mount folder.",
            },
        };
        switch (outcome) {
            .mounted => self.mounted = true,
            .idle => self.mounted = false,
            else => {},
        }
    }

    fn start(self: *View, action: Action) void {
        if (self.worker != null) return;
        self.action = action;
        self.outcome.store(.running, .release);
        self.status = switch (action) {
            .inspect => "Checking the mount folder…",
            .mount => "Connecting…",
            .unmount => "Disconnecting…",
            .open => "Opening folder…",
        };
        const folder = self.drive.allocator.dupe(u8, self.folder.text()) catch {
            self.status = "Could not allocate memory for the mount path.";
            return;
        };
        self.worker = std.Thread.spawn(.{}, work, .{ self, action, folder, self.cache }) catch {
            self.drive.allocator.free(folder);
            self.status = "Could not start JuiceFS.";
            return;
        };
    }

    fn work(self: *View, action: Action, folder: []const u8, cache: Cache) void {
        defer self.drive.allocator.free(folder);
        const result = self.perform(action, folder, cache) catch |err| switch (err) {
            error.MissingMetadataEndpoint => .missing_config,
            error.InvalidMetadataEndpoint => .invalid_config,
            error.ExpectedAbsolutePath => .bad_path,
            error.MountFolderOccupied => .occupied,
            else => .failed,
        };
        self.outcome.store(result, .release);
    }

    fn perform(self: *View, action: Action, folder: []const u8, cache: Cache) !Outcome {
        switch (action) {
            .inspect => {
                if (!std.fs.path.isAbsolute(folder)) return error.ExpectedAbsolutePath;
                return if (try self.drive.isMounted(folder)) .mounted else .idle;
            },
            .mount => {
                if (std.fs.path.isAbsolute(folder) and try self.drive.isMounted(folder)) return .mounted;
                try self.drive.mount(folder, cache);
                return .mounted;
            },
            .unmount => {
                try self.drive.unmount(folder);
                return .idle;
            },
            .open => {
                try self.drive.open(folder);
                return .opened;
            },
        }
    }
};

pub fn main(init: std.process.Init) !void {
    const app = try nanoui.App.create(init, .{ .name = "LintDrive" });
    defer app.destroy();
    var view: View = .{ .drive = .{
        .allocator = init.gpa,
        .io = init.io,
        .juicefs = init.environ_map.get("LINTDRIVE_JUICEFS_BIN") orelse "juicefs",
        .endpoint = init.environ_map.get("LINTDRIVE_METADATA_ENDPOINT"),
    } };
    if (init.environ_map.get("LINTDRIVE_MOUNT_POINT")) |path| view.folder.set(path);
    if (view.folder.text().len != 0) view.start(.inspect);
    defer if (view.worker) |thread| thread.join();
    var theme = ui.Theme.light;
    theme.accent = .hex(0x1d1d1f);
    theme.accent_hover = .hex(0x35353a);
    _ = try app.newWindow(.{
        .title = "LintDrive",
        .width = 530,
        .height = 365,
        .theme = theme,
        .content = .{ .view = .init(&view, View.render) },
    });
    try app.run();
}
