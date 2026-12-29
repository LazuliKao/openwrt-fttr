// SPDX-License-Identifier: Apache-2.0
// V0 dedicated VLAN devices and bridges. Preparation preserves old network
// objects; the final switch and dependency-checked cleanup are separate files.
const std = @import("std");
const plan = @import("management_plan.zig");
const locate = @import("management_locator.zig");
const uci = @import("uci.zig");
const abi = @import("uci_library.zig");

const pkg = "network";
const eql = std.mem.eql;
const Tag = enum { bridge, vlan, interface };

pub const Port = struct {
    role: Role,
    ifname: []const u8,
    tagged: bool = false,
    untagged: bool = false,

    pub const Role = enum { uplink, lan1, lan2, lan3, lan4 };
    fn id(self: Port) plan.Id {
        return plan.locatorId(.topology, "port", .virtual, @tagName(self.role));
    }
};

/// The local profile supplies authoritative runtime ownership / dependency
/// checks in addition to the UCI structural checks here. This is required
/// for any change of membership and for deletion, including historical types.
pub const Policy = struct {
    context: *const anyopaque,
    ports: []const Port,
    canRetire: *const fn (*const anyopaque, plan.Id) bool,
    canBind: *const fn (*const anyopaque, []const u8, []const u8) bool,
    canTag: *const fn (*const anyopaque, []const u8, u16, []const u8) bool,
    canUnbind: *const fn (*const anyopaque, []const u8, []const u8) bool,

    fn port(self: Policy, id: plan.Id, tagged: bool) !Port {
        var match: ?Port = null;
        for (self.ports) |p| {
            if (!eql(u8, &id, &p.id())) continue;
            if (match != null or p.ifname.len == 0 or p.ifname.len >= 16 or
                !(if (tagged) p.tagged else p.untagged)) return error.UnsupportedPort;
            match = p;
        }
        return match orelse error.UnsupportedPort;
    }
};

const Intent = struct {
    entry: plan.Entry,
    tag: Tag,
    parent: ?plan.Id = null,
    vid: ?u16 = null,
    members: ?plan.Field = null,

    fn decode(entry: plan.Entry) !Intent {
        const name = entry.name orelse return error.InvalidPlan;
        if (entry.source != .named or !generatedName(name)) return error.InvalidPlan;
        var fields = entry.options();
        var role: ?Tag = null;
        var parent: ?plan.Id = null;
        var vid: ?u16 = null;
        var members: ?plan.Field = null;
        var inner_name = false;
        const is_interface = eql(u8, entry.kind, "interface");
        if (!is_interface and !eql(u8, entry.kind, "device")) return error.InvalidPlan;
        while (try fields.next()) |f| {
            if (eql(u8, f.option, "type") and !is_interface and f.kind == .text) {
                role = if (eql(u8, f.value, "bridge")) .bridge else if (eql(u8, f.value, "8021q")) .vlan else return error.InvalidPlan;
            } else if (eql(u8, f.option, "proto") and is_interface and f.kind == .text and eql(u8, f.value, "none")) {
                role = .interface;
            } else if (eql(u8, f.option, "name") and !is_interface and f.kind == .text and eql(u8, f.value, name)) {
                inner_name = true;
            } else if (eql(u8, f.option, if (is_interface) "device" else "ifname")) {
                parent = try f.reference();
            } else if (eql(u8, f.option, "vid") and !is_interface) {
                vid = try f.number();
            } else if (eql(u8, f.option, "ports") and !is_interface and f.kind == .references) {
                members = f;
            } else return error.InvalidPlan;
        }
        const tag = role orelse return error.InvalidPlan;
        if (switch (tag) {
            .vlan => !inner_name or parent == null or vid == null or vid.? == 0 or vid.? > 4094 or members != null or
                std.mem.indexOfScalar(u8, "u1234", name[5]) == null,
            .bridge => !inner_name or parent != null or vid != null or members == null or name[5] != 'b',
            .interface => parent == null or vid != null or members != null or name[5] != 'i',
        }) return error.InvalidPlan;
        return .{ .entry = entry, .tag = tag, .parent = parent, .vid = vid, .members = members };
    }
};

const Existing = struct { id: plan.Id, section: locate.Section, action: ?plan.Action = null };

fn generatedName(name: []const u8) bool {
    if (name.len != 15 or !std.mem.startsWith(u8, name, "fttr_") or name[6] != '_') return false;
    for (name[7..]) |c| if (!((c >= 'a' and c <= 'z') or (c >= '2' and c <= '7'))) return false;
    return true;
}

fn find(intents: []const Intent, id: plan.Id, tag: Tag) ?Intent {
    for (intents) |item| if (item.tag == tag and eql(u8, &item.entry.id, &id)) return item;
    return null;
}

fn put(ctx: *uci.Context, section: []const u8, option: []const u8, value: []const u8) !bool {
    if (try ctx.scalar(pkg, section, option)) |before| if (eql(u8, before, value)) return false;
    try ctx.mutate(.set, pkg, section, option, value);
    return true;
}

const Members = struct {
    items: [locate.max_objects][]const u8 = undefined,
    len: usize = 0,

    fn has(self: *const Members, name: []const u8) bool {
        for (self.items[0..self.len]) |value| if (eql(u8, name, value)) return true;
        return false;
    }

    fn add(self: *Members, name: []const u8) !void {
        if (self.len == self.items.len) return error.TooLarge;
        if (self.has(name)) return error.Conflict;
        self.items[self.len] = name;
        self.len += 1;
    }

    fn matches(self: *const Members, ctx: *uci.Context, section: []const u8) !bool {
        var storage: [16]u8 = undefined;
        for (0..self.len) |i| {
            const current = ctx.get(pkg, section, "ports", i, &storage) catch |err| switch (err) {
                error.NotFound => return false,
                else => return err,
            };
            if (!eql(u8, current.data, self.items[i])) return false;
        }
        if (ctx.get(pkg, section, "ports", self.len, &storage)) |_| return false else |err| {
            if (err != error.NotFound) return err;
        }
        return true;
    }

    fn write(self: *const Members, ctx: *uci.Context, section: []const u8) !bool {
        if (try self.matches(ctx, section)) return false;
        var scratch: [16]u8 = undefined;
        if (ctx.get(pkg, section, "ports", 0, &scratch)) |_| {
            try ctx.mutate(.delete, pkg, section, "ports", null);
        } else |err| if (err != error.NotFound) return err;
        for (self.items[0..self.len]) |item| try ctx.mutate(.add_list, pkg, section, "ports", item);
        return true;
    }
};

fn checkVlanCollision(ctx: *uci.Context, section_name: []const u8, parent: []const u8, vid: u16) !void {
    var n: usize = 0;
    while (true) : (n += 1) {
        const section = ctx.sectionAt(pkg, n) catch |err| switch (err) {
            error.NotFound => return,
            else => return err,
        };
        if (eql(u8, section.name, section_name) or !eql(u8, section.section_type, "device")) continue;
        if (!eql(u8, (try ctx.scalar(pkg, section.name, "type")) orelse continue, "8021q")) continue;
        if (!eql(u8, (try ctx.scalar(pkg, section.name, "ifname")) orelse return error.Conflict, parent)) continue;
        const value = (try ctx.scalar(pkg, section.name, "vid")) orelse return error.Conflict;
        if ((std.fmt.parseInt(u16, value, 10) catch return error.Conflict) == vid) return error.Conflict;
    }
}

fn memberOccupied(ctx: *uci.Context, bridge: []const u8, name: []const u8) !bool {
    var n: usize = 0;
    var storage: [256]u8 = undefined;
    while (true) : (n += 1) {
        const section = ctx.sectionAt(pkg, n) catch |err| switch (err) {
            error.NotFound => return false,
            else => return err,
        };
        if (eql(u8, section.name, bridge)) continue;
        var index: usize = 0;
        while (true) : (index += 1) {
            const field = ctx.get(pkg, section.name, "ports", index, &storage) catch |err| switch (err) {
                error.NotFound => break,
                else => return err,
            };
            var names = std.mem.tokenizeAny(u8, field.data, " \t");
            while (names.next()) |candidate| if (eql(u8, name, candidate)) return true;
        }
    }
}

pub const Candidate = struct { prepare: ?[]u8, switch_ports: ?[]u8, cleanup: ?[]u8 };

/// Distinct contexts are not required: each candidate is serialized from the
/// result of the previous stage, and nothing is committed by this function.
/// `switch_ports` precedes the WLAN switch; `cleanup` succeeds it only after
/// the executor independently verifies the old WLAN references are inactive.
pub fn render(lib: *abi.Library, baseline: plan.Id, document: plan.Plan, original: []u8, policy: Policy, prepared: []u8, switched: []u8, cleaned: []u8) !Candidate {
    errdefer {
        std.crypto.secureZero(u8, prepared);
        std.crypto.secureZero(u8, switched);
        std.crypto.secureZero(u8, cleaned);
    }
    var ctx = try uci.Context.init(lib);
    defer ctx.deinit();
    try ctx.importMemory(pkg, original);
    var sections: [locate.max_objects]locate.Section = undefined;
    const all = try locate.collect(&ctx, pkg, &sections);
    var existing: [locate.max_objects]Existing = undefined;
    var old_count: usize = 0;
    for (all, 0..) |item, index| {
        if (item.name == null or !std.mem.startsWith(u8, item.name.?, "fttr_")) continue;
        const id = try item.identity(.network, baseline, all, index);
        if (id.source == .observation) return error.Conflict;
        for (existing[0..old_count]) |other| if (eql(u8, &other.id, &id.id)) return error.Conflict;
        existing[old_count] = .{ .id = id.id, .section = item };
        old_count += 1;
    }
    var intents: [locate.max_objects]Intent = undefined;
    var count: usize = 0;
    var entries = document;
    while (try entries.nextEntry()) |entry| {
        if (entry.package != .network) continue;
        const name = entry.name orelse return error.InvalidPlan;
        if (!std.mem.startsWith(u8, name, "fttr_")) return error.Protected;
        var old: ?*Existing = null;
        for (existing[0..old_count]) |*item| if (eql(u8, &entry.id, &item.id)) {
            old = item;
            break;
        };
        switch (entry.action) {
            .ensure => {
                if (old) |item| item.action = .ensure;
                if (count == intents.len) return error.TooLarge;
                intents[count] = try Intent.decode(entry);
                count += 1;
            },
            .remove => {
                const item = old orelse return error.Conflict;
                if (!policy.canRetire(policy.context, entry.id)) return error.Protected;
                item.action = .remove;
            },
        }
    }
    for (existing[0..old_count]) |item| if (item.action == null) return error.IncompleteTarget;
    try checkGraph(intents[0..count]);

    var prepare_changes = false;
    for ([_]Tag{ .vlan, .bridge, .interface }) |tag| for (intents[0..count]) |item| {
        if (item.tag != tag) continue;
        const name = item.entry.name.?;
        const old = ctx.sectionByName(pkg, name) catch |err| switch (err) {
            error.NotFound => null,
            else => return err,
        };
        if (old) |section| {
            if (section.anonymous or !eql(u8, section.section_type, item.entry.kind)) return error.Conflict;
        } else {
            // Prevent collisions with an anonymously located kernel device.
            var section_index: usize = 0;
            while (ctx.sectionAt(pkg, section_index)) |section| : (section_index += 1) {
                if (!eql(u8, section.section_type, "device")) continue;
                if (try ctx.scalar(pkg, section.name, "name")) |actual| if (eql(u8, actual, name)) return error.Conflict;
            } else |err| if (err != error.NotFound) return err;
            try ctx.mutate(.set, pkg, name, null, item.entry.kind);
            prepare_changes = true;
        }
        switch (tag) {
            .vlan => {
                const parent = try policy.port(item.parent.?, true);
                if (!policy.canTag(policy.context, parent.ifname, item.vid.?, name)) return error.Protected;
                try checkVlanCollision(&ctx, name, parent.ifname, item.vid.?);
                var vid_buffer: [5]u8 = undefined;
                const vid = try std.fmt.bufPrint(&vid_buffer, "{d}", .{item.vid.?});
                if (old != null) {
                    try require(&ctx, name, "type", "8021q");
                    try require(&ctx, name, "name", name);
                    try require(&ctx, name, "ifname", parent.ifname);
                    try require(&ctx, name, "vid", vid);
                } else {
                    try ctx.mutate(.set, pkg, name, "type", "8021q");
                    try ctx.mutate(.set, pkg, name, "name", name);
                    try ctx.mutate(.set, pkg, name, "ifname", parent.ifname);
                    try ctx.mutate(.set, pkg, name, "vid", vid);
                }
            },
            .bridge => {
                if (old != null) {
                    try require(&ctx, name, "name", name);
                    try require(&ctx, name, "type", "bridge");
                } else {
                    try ctx.mutate(.set, pkg, name, "type", "bridge");
                    try ctx.mutate(.set, pkg, name, "name", name);
                }
                const desired = try bridgeMembers(item, intents[0..count], policy, true);
                // Preserve existing membership (including raw LAN bindings)
                // while adding only a free VLAN-backed member.
                var active: Members = .{};
                var copies: [locate.max_objects][16]u8 = undefined;
                var index: usize = 0;
                while (index < copies.len) : (index += 1) {
                    const value = ctx.get(pkg, name, "ports", index, &copies[index]) catch |err| switch (err) {
                        error.NotFound => break,
                        else => return err,
                    };
                    try active.add(value.data);
                }
                for (desired.items[0..desired.len]) |member| {
                    if (active.has(member)) continue;
                    if (try memberOccupied(&ctx, name, member)) return error.Conflict;
                    if (!policy.canBind(policy.context, name, member)) return error.Protected;
                    try active.add(member);
                }
                prepare_changes = (try active.write(&ctx, name)) or prepare_changes;
            },
            .interface => {
                const bridge = (find(intents[0..count], item.parent.?, .bridge) orelse return error.InvalidPlan).entry.name.?;
                if (old != null) {
                    try require(&ctx, name, "proto", "none");
                    try require(&ctx, name, "device", bridge);
                } else {
                    try ctx.mutate(.set, pkg, name, "proto", "none");
                    try ctx.mutate(.set, pkg, name, "device", bridge);
                }
            },
        }
    };
    const first = if (prepare_changes) try ctx.exportMemory(pkg, prepared) else null;
    var switch_changes = false;
    var occupied: Members = .{};
    for (intents[0..count]) |item| {
        if (item.tag != .bridge) continue;
        const name = item.entry.name.?;
        const members = try bridgeMembers(item, intents[0..count], policy, false);
        for (members.items[0..members.len]) |member| {
            try occupied.add(member);
            if (!policy.canBind(policy.context, name, member)) return error.Protected;
            // A live member cannot appear in two bridges in the switch
            // candidate. In particular, retirement is not an approval to
            // attach the member elsewhere before the old bridge detaches.
            if (try memberOccupied(&ctx, name, member)) return error.Conflict;
        }
        var index: usize = 0;
        var storage: [16]u8 = undefined;
        while (true) : (index += 1) {
            const previous = ctx.get(pkg, name, "ports", index, &storage) catch |err| switch (err) {
                error.NotFound => break,
                else => return err,
            };
            if (!members.has(previous.data) and !policy.canUnbind(policy.context, name, previous.data)) return error.Protected;
        }
        switch_changes = (try members.write(&ctx, name)) or switch_changes;
    }
    const second = if (switch_changes) try ctx.exportMemory(pkg, switched) else null;

    var removed = false;
    for (existing[0..old_count]) |item| {
        if (item.action.? != .remove) continue;
        try ctx.mutate(.delete, pkg, item.section.info.name, null, null);
        removed = true;
    }
    return .{ .prepare = first, .switch_ports = second, .cleanup = if (removed) try ctx.exportMemory(pkg, cleaned) else null };
}

fn require(ctx: *uci.Context, section: []const u8, option: []const u8, expected: []const u8) !void {
    if (!eql(u8, (try ctx.scalar(pkg, section, option)) orelse return error.Conflict, expected)) return error.Conflict;
}

fn checkGraph(intents: []const Intent) !void {
    var users: [locate.max_objects]u16 = @splat(0);
    for (intents) |owner| switch (owner.tag) {
        .vlan => {},
        .interface => for (intents, 0..) |item, i| {
            if (item.tag == .bridge and eql(u8, &owner.parent.?, &item.entry.id)) users[i] += 1;
        },
        .bridge => {
            var members = try owner.members.?.references();
            while (try members.next()) |id| {
                for (intents, 0..) |item, i| if (item.tag == .vlan and eql(u8, &id, &item.entry.id)) {
                    users[i] += 1;
                    if (users[i] > 1) return error.Conflict;
                };
            }
        },
    };
    for (intents, 0..) |item, i| if (item.tag != .interface and users[i] != 1) return error.InvalidPlan;
}

fn bridgeMembers(item: Intent, intents: []const Intent, policy: Policy, staged: bool) !Members {
    var refs = try item.members.?.references();
    var result: Members = .{};
    var uplink = false;
    var service_vid: ?u16 = null;
    while (try refs.next()) |id| {
        if (find(intents, id, .vlan)) |lower| {
            const port = try policy.port(lower.parent.?, true);
            if (port.role == .uplink) {
                if (uplink) return error.Conflict;
                uplink = true;
            }
            if (service_vid != null and service_vid.? != lower.vid.?) return error.InvalidPlan;
            service_vid = lower.vid;
            try result.add(lower.entry.name.?);
        } else {
            const port = try policy.port(id, false);
            if (port.role == .uplink) return error.InvalidPlan;
            if (!staged) try result.add(port.ifname);
        }
    }
    if (!uplink) return error.InvalidPlan;
    return result;
}

extern "c" fn getenv([*:0]const u8) ?[*:0]const u8;

test "Rust V0 plan prepares tagged uplink, switches LAN and cleans retired network in order" {
    const t = std.testing;
    const Fixture = struct {
        fn retire(context: *const anyopaque, _: plan.Id) bool {
            return (@as(*const bool, @ptrCast(context))).*;
        }
        fn bind(_: *const anyopaque, _: []const u8, _: []const u8) bool {
            return true;
        }
        fn tag(_: *const anyopaque, parent: []const u8, vid: u16, _: []const u8) bool {
            return eql(u8, parent, "pon0") and vid == 123;
        }
    };
    const lib_path = getenv("FTTR_TEST_LIBUCI") orelse return error.SkipZigTest;
    var lib = try abi.Library.openPath(std.mem.span(lib_path));
    defer lib.close();
    const hex = @embedFile("testdata/management-v0-plan.hex");
    var encoded: [hex.len / 2]u8 = undefined;
    var lines = std.mem.tokenizeScalar(u8, hex, '\n');
    var size: usize = 0;
    while (lines.next()) |line| size += (try std.fmt.hexToBytes(encoded[size..], std.mem.trimEnd(u8, line, "\r"))).len;
    const doc = try plan.Plan.decode(encoded[0..size]);
    const ports = [_]Port{
        .{ .role = .uplink, .ifname = "pon0", .tagged = true },
        .{ .role = .lan1, .ifname = "lan1", .untagged = true },
    };
    var allow = false;
    const policy: Policy = .{ .context = &allow, .ports = &ports, .canRetire = Fixture.retire, .canBind = Fixture.bind, .canTag = Fixture.tag, .canUnbind = Fixture.bind };
    var old = ("config interface 'lan'\n option proto 'static'\n option ipaddr '192.0.2.1'\n" ++
        "config device 'fttr_old'\n option name 'fttr_old'\n option type 'bridge'\n").*;
    var first: [4096]u8 = undefined;
    var next: [4096]u8 = undefined;
    var last: [4096]u8 = undefined;
    try t.expectError(error.Protected, render(&lib, @splat(1), doc, &old, policy, &first, &next, &last));
    allow = true;
    const candidates = try render(&lib, @splat(1), doc, &old, policy, &first, &next, &last);
    var stages = [_]?[]u8{ candidates.prepare, candidates.switch_ports, candidates.cleanup };
    for (&stages, 0..) |bytes, i| {
        var ctx = try uci.Context.init(&lib);
        defer ctx.deinit();
        try ctx.importMemory(pkg, bytes.?);
        try t.expectEqualStrings("192.0.2.1", (try ctx.scalar(pkg, "lan", "ipaddr")).?);
        const bridge = try ctx.sectionAt(pkg, if (i == 2) 2 else 3);
        var value: [64]u8 = undefined;
        const uplink = try ctx.get(pkg, bridge.name, "ports", 0, &value);
        try t.expect(std.mem.startsWith(u8, uplink.data, "fttr_u_"));
        if (i == 0) try t.expectError(error.NotFound, ctx.get(pkg, bridge.name, "ports", 1, &value)) else try t.expectEqualStrings("lan1", (try ctx.get(pkg, bridge.name, "ports", 1, &value)).data);
        if (i == 2) try t.expectError(error.NotFound, ctx.sectionByName(pkg, "fttr_old")) else _ = try ctx.sectionByName(pkg, "fttr_old");
    }
}
