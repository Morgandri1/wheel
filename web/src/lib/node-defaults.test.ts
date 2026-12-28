// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { describe, expect, it } from "vitest";
import { defaultConfigFor, newNodeInput } from "./node-defaults";
import { NODE_TYPES } from "@/lib/schema";

describe("defaultConfigFor — the config an engine will actually accept", () => {
  it("has a default for every user-placeable type", () => {
    for (const type of NODE_TYPES) {
      if (type === "extension") continue;
      expect(defaultConfigFor(type), type).toBeDefined();
    }
  });

  it("throws for extension rather than inventing a fake {extension, kind, version}", () => {
    // Nothing in the UI should ever reach this — PALETTE_ORDER excludes "extension" — so a throw
    // here is a loud signal that something called it anyway, not a user-facing failure mode.
    expect(() => defaultConfigFor("extension")).toThrow(/registered kind/);
  });
});

describe("newNodeInput", () => {
  it("pairs the type with a config that actually matches it", () => {
    const input = newNodeInput("ctx", "notes", { x: 0, y: 0 });
    expect(input).toEqual({ name: "notes", type: "ctx", position: { x: 0, y: 0 }, config: { markdown: "" } });
  });
});
