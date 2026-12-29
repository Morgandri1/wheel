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
