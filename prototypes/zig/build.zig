const std = @import("std");

pub fn build(b: *std.Build) void {
    const target = b.standardTargetOptions(.{});
    const optimize = b.standardOptimizeOption(.{});
    const headless = b.option(bool, "headless", "Build the command-line client only") orelse false;
    const cli = b.addExecutable(.{
        .name = "lintdrive-zig-cli",
        .root_module = b.createModule(.{
            .root_source_file = b.path("src/cli.zig"),
            .target = target,
            .optimize = optimize,
        }),
    });
    b.installArtifact(cli);

    if (!headless) {
        const nanoui = b.dependency("nanoui", .{ .target = target, .optimize = optimize }).module("nanoui");
        const desktop = b.addExecutable(.{
            .name = "lintdrive-zig",
            .root_module = b.createModule(.{
                .root_source_file = b.path("src/main.zig"),
                .target = target,
                .optimize = optimize,
                .imports = &.{.{ .name = "nanoui", .module = nanoui }},
            }),
        });
        if (target.result.os.tag == .windows) desktop.subsystem = .windows;
        b.installArtifact(desktop);
        b.step("run", "Run the LintDrive desktop").dependOn(&b.addRunArtifact(desktop).step);
    }

    const tests = b.addTest(.{
        .root_module = b.createModule(.{
            .root_source_file = b.path("src/drive.zig"),
            .target = target,
            .optimize = optimize,
        }),
    });
    b.step("test", "Validate endpoint and mount settings").dependOn(&b.addRunArtifact(tests).step);
}
