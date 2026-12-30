// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { ScriptPermission } from "./script-permission";

afterEach(cleanup);

const WARNING = "Warning: a script can read the project's secrets, and so can any agent allowed to write scripts";

describe("whether an agent may write scripts", () => {
  it("is a real toggle for an Admin, turning it on", () => {
    const onChange = vi.fn();
    render(<ScriptPermission allowed={false} tier="admin" onChange={onChange} />);
    const toggle = screen.getByTestId("inspector-agent-may-write-scripts");
    expect(toggle.getAttribute("aria-checked")).toBe("false");
    fireEvent.click(toggle);
    expect(onChange).toHaveBeenCalledWith(true);
  });

  it("turns off for an Admin", () => {
    const onChange = vi.fn();
    render(<ScriptPermission allowed tier="admin" onChange={onChange} />);
    fireEvent.click(screen.getByTestId("inspector-agent-may-write-scripts"));
    expect(onChange).toHaveBeenCalledWith(false);
  });

  it("warns, in the plan's words, whenever it is on", () => {
    render(<ScriptPermission allowed tier="admin" onChange={vi.fn()} />);
    expect(screen.getByTestId("agent-may-write-scripts-warning").textContent).toBe(WARNING);
  });

  it("says nothing alarming while it is off", () => {
    render(<ScriptPermission allowed={false} tier="admin" onChange={vi.fn()} />);
    expect(screen.queryByTestId("agent-may-write-scripts-warning")).toBeNull();
  });

  it.each(["prompter", "guest", undefined])("is read-only for %s, still showing the warning when on", (tier) => {
    render(<ScriptPermission allowed tier={tier} onChange={vi.fn()} />);
    expect(screen.queryByTestId("inspector-agent-may-write-scripts")).toBeNull();
    expect(screen.getByTestId("agent-may-write-scripts-readonly").textContent).toBe(
      "May write scripts. Only an Admin can change this.",
    );
    expect(screen.getByTestId("agent-may-write-scripts-warning").textContent).toBe(WARNING);
  });

  it("reads as not allowed, read-only, when off", () => {
    render(<ScriptPermission allowed={false} tier="prompter" onChange={vi.fn()} />);
    expect(screen.getByTestId("agent-may-write-scripts-readonly").textContent).toBe(
      "May not write scripts. Only an Admin can change this.",
    );
  });
});
