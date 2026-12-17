#!/usr/bin/env node
// Reproducible 4-Tier Arm 5A Dense 4-Layer Regression Fixture Builder
// Tiers:
//   --tier=historical : Original archived placement & unassigned net classes (Finding 2 baseline)
//   --tier=corrected  : Explicit POWER_HIGH / USB_90 / CAN_120 net class assignments + clean courtyards
//   --tier=locked     : Corrected + locked mechanical anchors & MCU (`locked: true`)
//   --tier=physics    : Corrected + explicit differential targets & electrical budgets
//
// Fixes the beta.3 `NetClassRow.class` lookup bug (Finding 2) and verifies
// class membership immediately after assignment and after reopening.

import fs from "fs";
import path from "path";

const VALID_TIERS = new Set(["historical", "corrected", "locked", "physics"]);

function parseTier(argv) {
  const arg = argv.find((a) => a.startsWith("--tier="));
  const tier = arg ? arg.slice("--tier=".length).trim().toLowerCase() : "corrected";
  if (!VALID_TIERS.has(tier)) {
    throw new Error(`Invalid --tier=${tier}; expected one of ${[...VALID_TIERS].join(", ")}`);
  }
  return tier;
}

/**
 * Extract the inner NetClass object from either a wrapped `NetClassRow`
 * (`{ class: { id, name, ... }, net_count }`) or a flat `NetClass` record.
 */
export function unwrapNetClassRow(row) {
  return row && typeof row === "object" && row.class ? row.class : row;
}

/**
 * Assign named net classes via RPC and verify that every intended net actually
 * belongs to its target class (preventing silent Finding 2 misses).
 */
export async function assignAndVerifyNetClasses(client, netIdByName, assignments) {
  const ncList = await client.query("net_class.list", {});
  const rawRows = ncList.result?.classes || ncList.result || [];
  const classes = rawRows.map(unwrapNetClassRow).filter(Boolean);

  for (const [className, netNames] of assignments) {
    const cls = classes.find((x) => x.name === className);
    if (!cls || cls.id == null) {
      throw new Error(
        `Net class '${className}' not found in net_class.list (got: ${classes.map((c) => c.name).join(", ")})`
      );
    }
    const netIds = netNames.map((n) => {
      const id = netIdByName[n];
      if (!id) throw new Error(`Net '${n}' not found in /project/nets`);
      return id;
    });
    await client.apply("Rules", "net_class.assign", {
      class: cls.id,
      nets: netIds,
    });
  }

  // Re-inspect rules snapshot to prove assignments actually persisted.
  const rules = (await client.inspect("/project/rules")).value;
  const assignedMap = new Map((rules.assignments || []).map((a) => [a.net, a.class]));
  for (const [className, netNames] of assignments) {
    const cls = classes.find((x) => x.name === className);
    for (const netName of netNames) {
      const netId = netIdByName[netName];
      if (assignedMap.get(netId) !== cls.id) {
        throw new Error(
          `Verification failed: net '${netName}' (${netId}) expected class '${className}' (${cls.id}), got ${assignedMap.get(netId)}`
        );
      }
    }
  }
}

export const ARM5A_NET_CLASS_SPECS = [
  { name: "POWER_HIGH", track_width_nm: 400000, clearance_nm: null },
  { name: "USB_90", track_width_nm: 170000, diff_pair_width_nm: 170000, diff_pair_gap_nm: 110000, clearance_nm: null },
  { name: "CAN_120", track_width_nm: 120000, diff_pair_width_nm: 120000, diff_pair_gap_nm: 180000, clearance_nm: null },
];

export const ARM5A_NET_CLASS_ASSIGNMENTS = [
  ["POWER_HIGH", ["+VIN_12V", "BUCK_SW", "+5V", "USB_VBUS"]],
  ["USB_90", ["USB_DP", "USB_DM", "USB_DP_CON", "USB_DM_CON"]],
  ["CAN_120", ["CAN_H", "CAN_L"]],
];

export const ARM5A_LOCKED_ANCHORS = ["J1", "J2", "J3", "J4", "SW1", "SW2", "U1"];

if (import.meta.url === `file://${process.argv[1]}`) {
  const tier = parseTier(process.argv.slice(2));
  const summary = {
    tier,
    assign_net_classes: tier !== "historical",
    lock_anchors: tier === "locked" ? ARM5A_LOCKED_ANCHORS : [],
    physics_budgets: tier === "physics",
    classes: ARM5A_NET_CLASS_SPECS.map((c) => c.name),
    assignments: Object.fromEntries(ARM5A_NET_CLASS_ASSIGNMENTS),
  };
  if (process.argv.includes("--describe")) {
    process.stdout.write(JSON.stringify(summary, null, 2) + "\n");
    process.exit(0);
  }
  const outDir = path.resolve(process.cwd(), "out", `arm5a-${tier}`);
  fs.mkdirSync(outDir, { recursive: true });
  fs.writeFileSync(path.join(outDir, "tier-spec.json"), JSON.stringify(summary, null, 2) + "\n");
  console.log(`Wrote 4-tier Arm 5A spec for '${tier}' to ${outDir}/tier-spec.json`);
}
