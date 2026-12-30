// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { VaultPanel } from "./vault-panel";
import type { EngineApi } from "@/lib/api";
import type { VaultNode } from "@/lib/schema";

vi.mock("@/components/ui/toast", () => ({ toast: vi.fn(), toastError: vi.fn() }));
afterEach(cleanup);
const node = { id: "vault", config: { keys: ["GITHUB_TOKEN"] } } as VaultNode;

function setup(deleteSecret = vi.fn().mockResolvedValue(undefined)) {
  const onChanged = vi.fn();
  render(<VaultPanel node={node} api={{ deleteSecret } as unknown as EngineApi} onChanged={onChanged} />);
  return { deleteSecret, onChanged };
}

describe("removing a vault secret", () => {
  it("requires confirmation and lets the operator cancel", () => {
    const { deleteSecret } = setup();
    fireEvent.click(screen.getByRole("button", { name: "Remove GITHUB_TOKEN" }));
    expect(deleteSecret).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(deleteSecret).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: "Remove GITHUB_TOKEN" })).toBeTruthy();
  });

  it("deletes the selected key and refreshes the board after success", async () => {
    const { deleteSecret, onChanged } = setup();
    fireEvent.click(screen.getByRole("button", { name: "Remove GITHUB_TOKEN" }));
    fireEvent.click(screen.getByRole("button", { name: "Confirm removal of GITHUB_TOKEN" }));
    await waitFor(() => expect(onChanged).toHaveBeenCalledOnce());
    expect(deleteSecret).toHaveBeenCalledWith("vault", "GITHUB_TOKEN");
  });

  it("keeps the key and allows retry when deletion fails", async () => {
    const { deleteSecret, onChanged } = setup(vi.fn().mockRejectedValue(new Error("offline")));
    fireEvent.click(screen.getByRole("button", { name: "Remove GITHUB_TOKEN" }));
    fireEvent.click(screen.getByRole("button", { name: "Confirm removal of GITHUB_TOKEN" }));
    await waitFor(() => expect((screen.getByRole("button", { name: "Confirm removal of GITHUB_TOKEN" }) as HTMLButtonElement).disabled).toBe(false));
    expect(deleteSecret).toHaveBeenCalledOnce();
    expect(onChanged).not.toHaveBeenCalled();
  });
});

describe("a value that looks like a Wheel API token", () => {
  const WARNING =
    "This looks like a Wheel API token. Anything on this board that can read this vault (agents, scripts, tools) can use the Wheel API as you, with your projects and data, until you revoke the token. Prefer a token made for this purpose, and revoke it when done.";
  const TOKEN = `wht_${"Ab3_-".repeat(8)}Ab3`;

  function typing() {
    const putSecret = vi.fn().mockResolvedValue(undefined);
    render(<VaultPanel node={node} api={{ putSecret } as unknown as EngineApi} onChanged={vi.fn()} />);
    return { putSecret };
  }

  it("warns in the add form as it is typed, before anything is sent", () => {
    const { putSecret } = typing();
    fireEvent.change(screen.getByTestId("inspector-vault-value"), { target: { value: "wht_abc123" } });
    expect(screen.getByTestId("vault-wht-warning").textContent).toBe(WARNING);
    expect(putSecret).not.toHaveBeenCalled();
  });

  it("warns on a key's replace field too", () => {
    typing();
    fireEvent.change(screen.getByTestId("vault-value-GITHUB_TOKEN"), { target: { value: "wht_abc123" } });
    expect(screen.getByTestId("vault-wht-warning-GITHUB_TOKEN").textContent).toBe(WARNING);
  });

  it("sees through leading whitespace a paste can bring", () => {
    typing();
    fireEvent.change(screen.getByTestId("inspector-vault-value"), { target: { value: "  wht_abc" } });
    expect(screen.getByTestId("vault-wht-warning")).toBeTruthy();
  });

  it.each([`WHEEL_TOKEN=${TOKEN}`, `Bearer ${TOKEN}`, `line1\n${TOKEN}`, `{"token":"${TOKEN}"}`])(
    "warns on a whole token anywhere in %j",
    (value) => {
      typing();
      fireEvent.change(screen.getByTestId("inspector-vault-value"), { target: { value } });
      expect(screen.getByTestId("vault-wht-warning").textContent).toBe(WARNING);
    },
  );

  it("warns on a multi-line paste, which the password field flattens", () => {
    typing();
    const field = screen.getByTestId("inspector-vault-value") as HTMLInputElement;
    fireEvent.change(field, { target: { value: `line1\n${TOKEN}` } });
    expect(field.value).toBe(`line1${TOKEN}`);
    expect(screen.getByTestId("vault-wht-warning")).toBeTruthy();
  });

  it.each(["ghp_abc", "sk-ant-oat01-x", "xwht_abc", `x${TOKEN.toUpperCase()}`, "WHT_abc", "wht", ""])("stays quiet for %j", (value) => {
    typing();
    fireEvent.change(screen.getByTestId("inspector-vault-value"), { target: { value } });
    fireEvent.change(screen.getByTestId("vault-value-GITHUB_TOKEN"), { target: { value } });
    expect(screen.queryByTestId("vault-wht-warning")).toBeNull();
    expect(screen.queryByTestId("vault-wht-warning-GITHUB_TOKEN")).toBeNull();
  });

  it("goes away once the value no longer looks like one", () => {
    typing();
    const field = screen.getByTestId("inspector-vault-value");
    fireEvent.change(field, { target: { value: "wht_abc" } });
    fireEvent.change(field, { target: { value: "ghp_abc" } });
    expect(screen.queryByTestId("vault-wht-warning")).toBeNull();
  });
});
