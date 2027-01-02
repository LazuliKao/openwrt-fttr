// SPDX-License-Identifier: Apache-2.0
// Compiles the complete V0 WLAN target against a private UCI context.
// Network candidates, topology/dependencies and radio capabilities are
// supplied by the local executor, never inferred from a request field.
const std = @import("std");
const plan = @import("management_plan.zig");
const locate = @import("management_locator.zig");
const uci = @import("uci.zig");
const abi = @import("uci_library.zig");

const package = "wireless";
const ap = "wifi-iface";
const radio_type = "wifi-device";
const eql = std.mem.eql;

pub const Encryption = enum {
    none,
    psk,
    psk2,
    psk_mixed,
    sae,
    sae_mixed,

    fn name(self: Encryption) []const u8 {
        return switch (self) {
            .psk_mixed => "psk-mixed",
            .sae_mixed => "sae-mixed",
            else => @tagName(self),
        };
    }

    fn parse(text: []const u8) !Encryption {
        inline for (std.enums.values(Encryption)) |item| {
            if (eql(u8, text, item.name())) return item;
        }
        return error.UnsupportedEncryption;
    }

    fn validate(self: Encryption, key: ?[]const u8) !void {
        if (self == .none) {
            if (key != null) return error.InvalidKey;
            return;
        }
        const value = key orelse return error.InvalidKey;
        if (self != .sae and self != .sae_mixed and value.len == 64) {
            for (value) |c| if (!std.ascii.isHex(c)) return error.InvalidKey;
        } else if (value.len < 8 or value.len > 63 or !plan.validLocator(value)) return error.InvalidKey;
    }
};

pub const Radio = struct {
    name: []const u8,
    modes: std.EnumSet(Encryption),
};

/// Local dependency proof for retirement: even when V0 owns the section, a
/// protected consumer (for example a management STA) can block removal.
pub const Retirement = struct {
    ctx: *const anyopaque,
    allowed: *const fn (*const anyopaque, plan.Id) bool,
};

const Key = union(enum) { keep, clear, value: []const u8 };
const Settings = struct {
    radio: ?plan.Id = null,
    network: ?plan.Id = null,
    network_set: bool = false,
    ssid: ?[]const u8 = null,
    disabled: ?bool = null,
    hidden: ?bool = null,
    mode_set: bool = false,
    encryption: ?Encryption = null,
    key: Key = .keep,

    fn decode(entry: plan.Entry) !Settings {
        var fields = entry.options();
        var out: Settings = .{};
        while (try fields.next()) |field| {
            const name = field.option;
            if (eql(u8, name, "mode")) {
                if (field.kind != .text or !eql(u8, field.value, "ap")) return error.BadFormat;
                out.mode_set = true;
            } else if (eql(u8, name, "device")) {
                out.radio = try field.reference();
            } else if (eql(u8, name, "network")) {
                out.network_set = true;
                if (field.kind != .delete) out.network = try field.reference();
            } else if (eql(u8, name, "ssid")) {
                if (field.kind != .text or field.value.len > 32 or !plan.validLocator(field.value)) return error.BadFormat;
                out.ssid = field.value;
            } else if (eql(u8, name, "disabled")) {
                out.disabled = try field.boolean();
            } else if (eql(u8, name, "hidden")) {
                out.hidden = try field.boolean();
            } else if (eql(u8, name, "encryption")) {
                if (field.kind != .text) return error.BadFormat;
                out.encryption = try Encryption.parse(field.value);
            } else if (eql(u8, name, "key")) {
                out.key = switch (field.kind) {
                    .delete => .clear,
                    .secret => .{ .value = field.value },
                    else => return error.BadFormat,
                };
            } else return error.BadFormat;
        }
        if (!out.mode_set or out.radio == null or !out.network_set or out.ssid == null or out.disabled == null or out.hidden == null or
            (!out.disabled.? and out.network == null)) return error.BadFormat;
        if (out.encryption) |mode| {
            switch (out.key) {
                .keep => return error.InvalidKey,
                .clear => try mode.validate(null),
                .value => |key| try mode.validate(key),
            }
        } else if (out.key != .keep) return error.InvalidKey;
        return out;
    }
};

const Existing = struct {
    identity: locate.Identity,
    section: []const u8,
    action: ?plan.Action = null,
};

fn findNetwork(ctx: *uci.Context, id: plan.Id) ![]const u8 {
    var sections: [locate.max_objects]locate.Section = undefined;
    const all = try locate.collect(ctx, "network", &sections);
    var match: ?[]const u8 = null;
    for (all) |entry| {
        const info = entry.info;
        if (info.anonymous or !eql(u8, info.section_type, "interface")) continue;
        if (!eql(u8, &id, &plan.locatorId(.network, "interface", .named, info.name))) continue;
        if (match != null) return error.InvalidBinding;
        if (!eql(u8, info.name, "lan") and (!std.mem.startsWith(u8, info.name, "fttr_i_") or
            !eql(u8, (try ctx.scalar("network", info.name, "proto")) orelse return error.InvalidBinding, "none"))) return error.InvalidBinding;
        match = info.name;
    }
    return match orelse error.InvalidBinding;
}

fn set(ctx: *uci.Context, section: []const u8, option: []const u8, desired: ?[]const u8) !bool {
    const current = try ctx.scalar(package, section, option);
    if (desired) |value| {
        if (current) |actual| if (eql(u8, actual, value)) return false;
        try ctx.mutate(.set, package, section, option, value);
    } else {
        var scratch: [1]u8 = undefined;
        defer std.crypto.secureZero(u8, &scratch);
        _ = ctx.get(package, section, option, 0, &scratch) catch |err| switch (err) {
            error.NotFound => return false,
            error.TooLarge => {},
            else => return err,
        };
        try ctx.mutate(.delete, package, section, option, null);
    }
    return true;
}

fn managedName(name: []const u8) bool {
    const prefix = "fttr_w_";
    if (name.len != prefix.len + 8 or !std.mem.startsWith(u8, name, prefix)) return false;
    for (name[prefix.len..]) |c| if (!((c >= 'a' and c <= 'z') or (c >= '2' and c <= '7'))) return false;
    return true;
}

/// Returns null for semantic equality. The caller can then retain the exact
/// original UCI bytes and skip reload. Any error discards all private edits.
pub fn render(lib: *abi.Library, network: *uci.Context, baseline_id: plan.Id, doc: plan.Plan, original: []u8, radios: []const Radio, retire: Retirement, out: []u8) !?[]u8 {
    errdefer std.crypto.secureZero(u8, out);
    var ctx = try uci.Context.init(lib);
    defer ctx.deinit();
    try ctx.importMemory(package, original);
    var sections: [locate.max_objects]locate.Section = undefined;
    const all = try locate.collect(&ctx, package, &sections);
    var old: [locate.max_objects]Existing = undefined;
    var count: usize = 0;
    for (all, 0..) |entry, i| {
        if (!eql(u8, entry.info.section_type, ap)) continue;
        const identity = try entry.identity(.wireless, baseline_id, all, i);
        for (old[0..count]) |existing| if (eql(u8, &existing.identity.id, &identity.id)) return error.Conflict;
        old[count] = .{ .identity = identity, .section = entry.info.name };
        count += 1;
    }
    var entries = doc;
    var changed = false;
    while (try entries.nextEntry()) |entry| {
        if (entry.package != .wireless) continue;
        if (!eql(u8, entry.kind, ap)) return error.Protected;
        var existing: ?*Existing = null;
        for (old[0..count]) |*item| {
            if (eql(u8, &entry.id, &item.identity.id) and entry.source == item.identity.source) {
                existing = item;
                break;
            }
        }
        switch (entry.action) {
            .remove => {
                const item = existing orelse return error.Conflict;
                if (!retire.allowed(retire.ctx, entry.id)) return error.Protected;
                item.action = .remove;
            },
            .ensure => {
                const name = entry.name orelse return error.BadFormat;
                if (entry.source != .named or !managedName(name)) return error.BadFormat;
                const settings = try Settings.decode(entry);
                const mode = settings.encryption;
                var radio: ?Radio = null;
                for (radios) |r| {
                    if (!eql(u8, &settings.radio.?, &plan.locatorId(.wireless, radio_type, .named, r.name))) continue;
                    if (radio != null) return error.Conflict;
                    const local = try ctx.sectionByName(package, r.name);
                    if (local.anonymous or !eql(u8, local.section_type, radio_type)) return error.InvalidRadio;
                    radio = r;
                }
                const r = radio orelse return error.InvalidRadio;
                const binding = if (settings.network) |id| try findNetwork(network, id) else null;
                if (mode) |encryption| if (!r.modes.contains(encryption)) return error.UnsupportedEncryption;
                if (existing) |item| {
                    if (!eql(u8, (try ctx.scalar(package, name, "mode")) orelse return error.Protected, "ap")) return error.Protected;
                    if (mode == null) {
                        const current = try Encryption.parse((try ctx.scalar(package, name, "encryption")) orelse return error.InvalidKey);
                        if (!r.modes.contains(current)) return error.UnsupportedEncryption;
                        try current.validate(try ctx.scalar(package, name, "key"));
                    }
                    item.action = .ensure;
                } else {
                    if (mode == null) return error.InvalidKey;
                    if (ctx.sectionByName(package, name)) |_| return error.Conflict else |err| if (err != error.NotFound) return err;
                    try ctx.mutate(.set, package, name, null, ap);
                    changed = true;
                }
                if (!settings.disabled.?) changed = (try set(&ctx, r.name, "disabled", "0")) or changed;
                changed = (try set(&ctx, name, "mode", "ap")) or changed;
                changed = (try set(&ctx, name, "device", r.name)) or changed;
                changed = (try set(&ctx, name, "network", binding)) or changed;
                changed = (try set(&ctx, name, "ssid", settings.ssid)) or changed;
                changed = (try set(&ctx, name, "disabled", if (settings.disabled.?) "1" else "0")) or changed;
                changed = (try set(&ctx, name, "hidden", if (settings.hidden.?) "1" else "0")) or changed;
                if (mode) |encryption| changed = (try set(&ctx, name, "encryption", encryption.name())) or changed;
                switch (settings.key) {
                    .keep => {},
                    .clear => changed = (try set(&ctx, name, "key", null)) or changed,
                    .value => |key| changed = (try set(&ctx, name, "key", key)) or changed,
                }
            },
        }
    }
    // Delete only by the original context's resolved identifiers, never by
    // an @index which might shift when a previous removal compacts the list.
    for (old[0..count]) |item| {
        if ((item.action orelse return error.IncompleteTarget) != .remove) continue;
        try ctx.mutate(.delete, package, item.section, null, null);
        changed = true;
    }
    if (!changed) return null;
    return try ctx.exportMemory(package, out);
}

extern "c" fn getenv([*:0]const u8) ?[*:0]const u8;

test "V0 WLAN candidate creates desired AP, retires observed profiles and skips equal key" {
    const t = std.testing;
    const Fixture = struct {
        allow: bool,
        fn retire(raw: *const anyopaque, _: plan.Id) bool {
            return (@as(*const @This(), @ptrCast(@alignCast(raw)))).allow;
        }
        fn doc(operations: [][]const u8, scratch: []u8) !plan.Plan {
            std.sort.heap([]const u8, operations, {}, struct {
                fn less(_: void, lhs: []const u8, rhs: []const u8) bool {
                    return std.mem.order(u8, lhs[2..18], rhs[2..18]) == .lt;
                }
            }.less);
            scratch[0..4].* = .{ 0x84, 0, 1, 0x80 | @as(u8, @intCast(operations.len)) };
            var pos: usize = 4;
            for (operations) |op| {
                @memcpy(scratch[pos..][0..op.len], op);
                pos += op.len;
            }
            scratch[pos] = 0x80;
            return plan.Plan.decode(scratch[0 .. pos + 1]);
        }
    };
    const path = getenv("FTTR_TEST_LIBUCI") orelse return error.SkipZigTest;
    var lib = try abi.Library.openPath(std.mem.span(path));
    defer lib.close();
    var network = try uci.Context.init(&lib);
    defer network.deinit();
    var network_config = "config interface 'fttr_i_aaaaaaaa'\n option proto 'none'\nconfig interface 'lan'\n option proto 'static'\n".*;
    try network.importMemory("network", &network_config);
    var original = ("config wifi-device 'radio0'\n option channel '1'\n option disabled '1'\n" ++
        "config wifi-iface 'default_radio0'\n option mode 'ap'\n" ++
        "config wifi-iface\n option mode 'sta'\n").*;
    const radios = [_]Radio{.{ .name = "radio0", .modes = .initMany(&.{ .none, .psk2 }) }};
    var fixture: Fixture = .{ .allow = false };
    const gate: Retirement = .{ .ctx = &fixture, .allowed = Fixture.retire };
    const base: plan.Id = @splat(0x42);
    const create = comptime blk: {
        @setEvalBranchQuota(15000);
        break :blk "\x87\x50" ++ plan.locatorId(.wireless, ap, .named, "fttr_w_aaaaaaaa") ++
            "\x02\x6awifi-iface\x00\x6ffttr_w_aaaaaaaa\x01\x88" ++
            "\x83\x66device\x03\x50" ++ plan.locatorId(.wireless, radio_type, .named, "radio0") ++
            "\x83\x68disabled\x0a\xf4" ++
            "\x83\x6aencryption\x00\x64psk2" ++
            "\x83\x66hidden\x0a\xf4" ++
            "\x83\x63key\x06\x6dunit-test-key" ++
            "\x83\x64mode\x00\x62ap" ++
            "\x83\x67network\x03\x50" ++ plan.locatorId(.network, "interface", .named, "fttr_i_aaaaaaaa") ++
            "\x83\x64ssid\x00\x65Lab24";
    };
    const default_lan = comptime blk: {
        @setEvalBranchQuota(15000);
        const old = plan.locatorId(.network, "interface", .named, "fttr_i_aaaaaaaa");
        const replacement = plan.locatorId(.network, "interface", .named, "lan");
        var bytes: [create.len]u8 = create.*;
        const offset = std.mem.indexOf(u8, &bytes, &old).?;
        @memcpy(bytes[offset..][0..old.len], &replacement);
        break :blk bytes;
    };
    const remove_named = comptime blk: {
        @setEvalBranchQuota(50000);
        break :blk "\x87\x50" ++ plan.locatorId(.wireless, ap, .named, "default_radio0") ++
            "\x02\x6awifi-iface\x00\x6edefault_radio0\x02\x80";
    };
    const remove_observed = comptime blk: {
        @setEvalBranchQuota(50000);
        break :blk "\x87\x50" ++ locate.observedId(.wireless, base, 2) ++ "\x02\x6awifi-iface\x03\xf6\x02\x80";
    };
    var storage: [1024]u8 = undefined;
    var items = [_][]const u8{ create, remove_named, remove_observed };
    const document = try Fixture.doc(&items, &storage);
    var output: [2048]u8 = undefined;
    var second: [2048]u8 = undefined;
    try t.expectError(error.Protected, render(&lib, &network, base, document, &original, &radios, gate, &output));
    fixture.allow = true;
    const updated = (try render(&lib, &network, base, document, &original, &radios, gate, &output)).?;
    var result = try uci.Context.init(&lib);
    defer result.deinit();
    try result.importMemory(package, updated);
    try t.expectEqualStrings("1", (try result.scalar(package, "radio0", "channel")).?);
    try t.expectEqualStrings("0", (try result.scalar(package, "radio0", "disabled")).?);
    try t.expectEqualStrings("Lab24", (try result.scalar(package, "fttr_w_aaaaaaaa", "ssid")).?);
    try t.expectEqualStrings("fttr_i_aaaaaaaa", (try result.scalar(package, "fttr_w_aaaaaaaa", "network")).?);
    try t.expectError(error.NotFound, result.sectionAt(package, 2));
    items[0] = create;
    const remaining = try Fixture.doc(items[0..1], &storage);
    try t.expect((try render(&lib, &network, base, remaining, updated, &radios, gate, &second)) == null);
    items[0] = &default_lan;
    const to_lan = try Fixture.doc(items[0..1], &storage);
    const switched = (try render(&lib, &network, base, to_lan, updated, &radios, gate, &second)).?;
    var switched_ctx = try uci.Context.init(&lib);
    defer switched_ctx.deinit();
    try switched_ctx.importMemory(package, switched);
    try t.expectEqualStrings("lan", (try switched_ctx.scalar(package, "fttr_w_aaaaaaaa", "network")).?);
    try t.expectError(error.IncompleteTarget, render(&lib, &network, base, remaining, &original, &radios, gate, &second));
}
