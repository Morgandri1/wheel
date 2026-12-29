// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { test, expect, type Page } from "@playwright/test";
import { T } from "../testids";

/**
 * Zip ties on the packaged board (#173), in a real browser against the mock API.
 *
 * canvas.tsx, which wires picking, the "Tie N wires" bar and the tie layer together, has no unit
 * test: every module below it does, but nothing else proves the pieces meet. Ties are
 * browser-local drawing (localStorage, one key per project), so the stored value is read back
 * directly; a tie that renders but never saves would pass any check of the DOM alone.
 */

const KEY = (projectId: string) => `wheel.zipTies.${projectId}`;

async function signUpAndOpenOrbit(page: Page): Promise<string> {
  await page.goto("/sign-up", { waitUntil: "domcontentloaded" });
  await page.getByTestId(T.emailInput).fill(`zip-${Date.now()}-${Math.random().toString(36).slice(2, 8)}@example.test`);
  await page.getByTestId(T.passwordInput).fill("correct-horse-battery");
  await page.getByTestId(T.authSubmit).click({ noWaitAfter: true });
  await page.waitForURL(/\/app/, { timeout: 20_000 });
  await page.getByTestId("project-link-orbit").click();
  const start = page.getByTestId(T.projectStart);
  await expect(start.or(page.getByTestId(T.board))).toBeVisible({ timeout: 20_000 });
  if (await start.isVisible()) await start.click();
  await expect(page.getByTestId(T.board)).toBeVisible({ timeout: 20_000 });
  await expect(page.locator(".react-flow__edge").nth(1)).toBeAttached();
  return new URL(page.url()).pathname.split("/")[2]!;
}

/** React Flow edges are SVG paths; a pointer click at a box centre can miss a curve, so the click is dispatched on the edge itself. */
async function tieFirstTwoWires(page: Page) {
  const edges = page.locator(".react-flow__edge");
  await edges.nth(0).dispatchEvent("click");
  await edges.nth(1).dispatchEvent("click", { shiftKey: true });
  await expect(page.getByTestId("wire-pick-bar")).toContainText("2 wires picked");
  await page.getByTestId("btn-tie-wires").click();
  await expect(page.getByTestId("zip-tie")).toHaveCount(1);
}

async function stored(page: Page, projectId: string) {
  const raw = await page.evaluate((k) => localStorage.getItem(k), KEY(projectId));
  return raw ? (JSON.parse(raw) as { v: number; ties: { id: string; edges: string[]; orientation: string; at: { x: number; y: number } }[] }) : null;
}

async function reloadBoard(page: Page) {
  await page.reload({ waitUntil: "domcontentloaded" });
  await expect(page.getByTestId(T.board)).toBeVisible({ timeout: 20_000 });
  await expect(page.locator(".react-flow__edge").nth(1)).toBeAttached();
}

test.describe.serial("E2E-zip: zip ties on the packaged board", () => {
  test("E2E-zip-tie-persists: two picked wires tie into one band, saved per project, and survive a reload", async ({ page }) => {
    const projectId = await signUpAndOpenOrbit(page);
    await page.evaluate((k) => localStorage.removeItem(k), KEY(projectId));
    await reloadBoard(page);
    await tieFirstTwoWires(page);
    const saved = await stored(page, projectId);
    expect(saved?.v).toBe(1);
    expect(saved?.ties).toHaveLength(1);
    expect(saved?.ties[0]!.edges).toHaveLength(2);
    await reloadBoard(page);
    await expect(page.getByTestId("zip-tie")).toHaveCount(1);
  });

  test("E2E-zip-edit: rotate, drag and untie each change what is stored", async ({ page }) => {
    const projectId = await signUpAndOpenOrbit(page);
    await page.evaluate((k) => localStorage.removeItem(k), KEY(projectId));
    await reloadBoard(page);
    await tieFirstTwoWires(page);
    const tie = page.getByTestId("zip-tie");
    const before = (await stored(page, projectId))!.ties[0]!;

    await tie.click();
    await page.getByTestId("btn-zip-tie-rotate").click();
    await expect.poll(async () => (await stored(page, projectId))!.ties[0]!.orientation).not.toBe(before.orientation);

    const box = (await tie.boundingBox())!;
    await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
    await page.mouse.down();
    await page.mouse.move(box.x + box.width / 2 + 120, box.y + box.height / 2 + 60, { steps: 8 });
    await page.mouse.up();
    await expect.poll(async () => (await stored(page, projectId))!.ties[0]!.at.x).toBeGreaterThan(before.at.x + 50);

    const remove = page.getByTestId("btn-zip-tie-remove");
    if (!(await remove.isVisible())) await tie.click({ force: true });
    await remove.click();
    await expect(page.getByTestId("zip-tie")).toHaveCount(0);
    expect(await stored(page, projectId), "untying the last tie clears the project's key").toBeNull();
  });

  test("E2E-zip-hostile-storage: malformed or hostile stored ties never break the board or run as markup", async ({ page }) => {
    const projectId = await signUpAndOpenOrbit(page);
    const errors: string[] = [];
    page.on("pageerror", (e) => errors.push(e.message));
    let dialogs = 0;
    page.on("dialog", (d) => {
      dialogs++;
      void d.dismiss();
    });
    const edges = await page.locator(".react-flow__edge").evaluateAll((els) =>
      els.map((e) => e.getAttribute("data-testid")!.slice("rf__edge-".length)),
    );
    const cases: [string, string, number][] = [
      ["not JSON", "{{{", 0],
      ["another version", JSON.stringify({ v: 2, ties: [{ id: "x", edges: edges.slice(0, 2), at: { x: 0, y: 0 } }] }), 0],
      [
        "markup in ids and fields, a non-finite position",
        JSON.stringify({
          v: 1,
          ties: [
            { id: "<img src=x onerror=alert(1)>", edges: edges.slice(0, 2), at: { x: null, y: 0 } },
            { id: '"><svg onload=alert(2)>', edges: edges.slice(2, 4), at: { x: 10, y: 10 }, orientation: "<b>" },
          ],
        }),
        1,
      ],
      ["wires that do not exist", JSON.stringify({ v: 1, ties: [{ id: "ghost", edges: ["a:b:send", "c:d:send"], at: { x: 0, y: 0 } }] }), 0],
      [
        "thousands of ties claiming the same wires",
        JSON.stringify({ v: 1, ties: Array.from({ length: 5000 }, (_, i) => ({ id: `t${i}`, edges: edges.slice(0, 2), at: { x: i, y: i } })) }),
        1,
      ],
    ];
    for (const [label, raw, shown] of cases) {
      await page.evaluate(([k, v]) => localStorage.setItem(k, v), [KEY(projectId), raw] as const);
      await reloadBoard(page);
      await expect(page.getByTestId("zip-tie"), label).toHaveCount(shown);
    }
    expect(dialogs, "a stored id or field was run as markup").toBe(0);
    expect(errors, "the page threw on stored ties").toEqual([]);
    await page.evaluate((k) => localStorage.removeItem(k), KEY(projectId));
  });

  test("E2E-zip-prune: deleting a tied wire drops it from the tie, and a tie left with one wire goes", async ({ page }) => {
    const projectId = await signUpAndOpenOrbit(page);
    await page.evaluate((k) => localStorage.removeItem(k), KEY(projectId));
    await reloadBoard(page);
    await tieFirstTwoWires(page);
    const [from, to, type] = (await stored(page, projectId))!.ties[0]!.edges[0]!.split(":");
    const status = await page.evaluate(
      async ([id, body]) =>
        (
          await fetch(`/api/wheel/v1/projects/${id}/engine/v1/wires`, {
            method: "DELETE",
            headers: { "content-type": "application/json", "x-project-id": id },
            credentials: "same-origin",
            body: JSON.stringify(body),
          })
        ).status,
      [projectId, { from, to, type }] as const,
    );
    expect(status).toBeLessThan(300);
    await reloadBoard(page);
    await expect(page.getByTestId("zip-tie")).toHaveCount(0);
    expect(await stored(page, projectId), "the pruned tie is saved away, not just hidden").toBeNull();
    await page.evaluate(
      async ([id, body]) =>
        fetch(`/api/wheel/v1/projects/${id}/engine/v1/wires`, {
          method: "POST",
          headers: { "content-type": "application/json", "x-project-id": id },
          credentials: "same-origin",
          body: JSON.stringify(body),
        }),
      [projectId, { from, to, type }] as const,
    );
  });
});
