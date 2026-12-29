// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { describe, expect, it } from "vitest";
import { defaultConfigFor, newNodeInput } from "./node-defaults";
import { NODE_TYPES } from "@/lib/schema";

describe("defaultConfigFor — the config an engine will actually accept", () => {
  it("has a default for every type the palette can place", () => {
    for (const type of NODE_TYPES) {
      if (type === "extension") continue;
      expect(defaultConfigFor(type), type).toBeDefined();
    }
  });

  it("throws for extension rather than inventing a fake {extension, kind, version}", () => {
    // An extension node's config comes from the kind the user picks, so there is no default to
    // give. Nothing in the UI reaches this today (PALETTE_ORDER excludes "extension").
    expect(() => defaultConfigFor("extension")).toThrow(/no default/);
  });
});

describe("newNodeInput", () => {
  it("pairs the type with a config that actually matches it", () => {
    const input = newNodeInput("ctx", "notes", { x: 0, y: 0 });
    expect(input).toEqual({ name: "notes", type: "ctx", position: { x: 0, y: 0 }, config: { markdown: "" } });
  });
});
