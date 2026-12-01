const assert = require("node:assert/strict");
const fs = require("node:fs");
const test = require("node:test");
const ts = require("typescript");

require.extensions[".ts"] = (module, filename) => {
  const output = ts.transpileModule(fs.readFileSync(filename, "utf8"), {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
  });
  module._compile(output.outputText, filename);
};
const { applyPumpLayout } = require("../src/lib/pumpLayout.ts");

test("custom order and names survive status updates without changing command targets or readings", () => {
  const states = [
    { fp_id: "FP1", label: "Old 1", address_byte: 80, status: "DELIVERING", volume: 12.34, amount: 143144 },
    { fp_id: "FP2", label: "Old 2", address_byte: 81, status: "PRE_AUTHORIZED", nozzle_index: 3 },
  ];
  const before = structuredClone(states);
  const positions = [{ fp_id: "FP2", label: "Entrance" }, { fp_id: "FP1", label: "Exit" }];
  assert.deepEqual(applyPumpLayout(states, positions), [
    { ...states[1], label: "Entrance" }, { ...states[0], label: "Exit" },
  ]);
  assert.deepEqual(states, before);
  const polled = [{ ...states[0], volume: 13 }, states[1]];
  assert.equal(applyPumpLayout(polled, positions)[1].volume, 13);
  assert.equal(applyPumpLayout(polled, positions)[1].label, "Exit");
});

test("startup keeps the legacy order and unknown pumps remain accessible", () => {
  const states = ["FP2", "FP1", "FP10"].map((fp_id) => ({ fp_id, label: fp_id }));
  assert.deepEqual(applyPumpLayout(states).map((p) => p.fp_id), ["FP1", "FP10", "FP2"]);
  assert.deepEqual(applyPumpLayout(states, [{ fp_id: "FP2", label: "First" }, { fp_id: "removed", label: "Gone" }]).map((p) => p.fp_id), ["FP2", "FP1", "FP10"]);
});
