// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, render, screen } from "@testing-library/react";
import type { AuthMode } from "@/lib/auth";

const searchParams = vi.hoisted(() => ({ current: new URLSearchParams() }));
vi.mock("next/navigation", () => ({
  useRouter: () => ({ replace: vi.fn(), push: vi.fn() }),
  useSearchParams: () => searchParams.current,
}));
vi.mock("next/link", () => ({
  default: ({ replace, ...props }: { replace?: boolean } & React.AnchorHTMLAttributes<HTMLAnchorElement>) => (
    <a {...props} data-replace={replace ? "true" : undefined} />
  ),
}));

/**
 * The sign-in form is the one place in the app where a user types a secret, so the only thing
 * tested here is that the secret cannot escape into a URL.
 *
 * The mode is what the server told the page, recorded in @/lib/auth. It is set here the way
 * <RuntimeConfig> sets it; otherwise the screen renders the "not in local mode" notice and there is
 * no form to assert on.
 */
async function renderScreen(mode: "sign-in" | "sign-up", authMode: AuthMode = "local", search = "") {
  vi.resetModules();
  vi.stubGlobal("fetch", vi.fn(async () => Response.json({ user: null })));
  searchParams.current = new URLSearchParams(search);
  (await import("@/lib/auth")).setAuthMode(authMode);
  const { AuthScreen } = await import("@/components/auth/auth-screen");
  return render(<AuthScreen mode={mode} />);
}

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  searchParams.current = new URLSearchParams();
});

/**
 * A new visitor an invite link sent to sign up (or an existing member sent to sign in) must not
 * lose that destination on the toggle: `next-path.ts`'s own function re-validates it either side,
 * so passing the raw value here is not a second trust decision, just not dropping it in transit.
 */
describe("the sign-in/sign-up toggle carries `next` along", () => {
  it("adds next to the sign-up link when signing in was not the destination", async () => {
    await renderScreen("sign-in", "local", "?next=%2Fapp%2Finvite%2Fwi_abc");
    const href = screen.getByTestId("link-auth-switch").getAttribute("href");
    expect(href).toBe("/sign-up?next=%2Fapp%2Finvite%2Fwi_abc");
  });

  it("adds next to the sign-in link the other way", async () => {
    await renderScreen("sign-up", "local", "?next=%2Fapp%2Finvite%2Fwi_abc");
    const href = screen.getByTestId("link-auth-switch").getAttribute("href");
    expect(href).toBe("/sign-in?next=%2Fapp%2Finvite%2Fwi_abc");
  });

  it("replaces the history entry, so Back never returns to a screen holding an invite token", async () => {
    await renderScreen("sign-in", "local", "?next=%2Fapp%2Finvite%2Fwi_abc");
    expect(screen.getByTestId("link-auth-switch").getAttribute("data-replace")).toBe("true");
  });

  it("carries no query string at all when there was nothing to carry", async () => {
    await renderScreen("sign-in");
    expect(screen.getByTestId("link-auth-switch").getAttribute("href")).toBe("/sign-up");
  });
});

/**
 * Every <form> in web/, not just this one. A GET form serialises its NAMED fields into the URL on
 * any submission we do not intercept — and "no field is named today" is one password-manager
 * attribute away from being false. Pinning the rule for all forms is what stops the next one
 * being written the leaky way.
 */
describe("no form in web/ is a GET form", () => {
  it("declares method=post everywhere a <form> is used", async () => {
    const { readFileSync, readdirSync, statSync } = await import("node:fs");
    const { join } = await import("node:path");
    const files: string[] = [];
    const walk = (dir: string) => {
      for (const entry of readdirSync(dir)) {
        const full = join(dir, entry);
        if (statSync(full).isDirectory()) walk(full);
        else if (full.endsWith(".tsx") && !full.endsWith(".test.tsx")) files.push(full);
      }
    };
    walk("src");

    const offenders: string[] = [];
    for (const file of files) {
      const text = readFileSync(file, "utf8");
      for (const match of text.matchAll(/<form\b([\s\S]{0,400}?)>/g)) {
        if (!/method=["{]?["']?post/i.test(match[1]!)) offenders.push(file);
      }
    }
    expect(offenders).toEqual([]);
  });
});

describe("the auth form cannot leak credentials into a URL", () => {
  // Production bug: a click before React hydrated ran the BROWSER's submission rather than ours.
  // A form with no method defaults to GET, which serialises every named field into the query
  // string — so the password landed in the URL, and from there in history, the Referer header and
  // the CDN's access logs. preventDefault could not help: its handler was not attached yet.
  it("declares POST, so a submission we do not control cannot put fields in the URL", async () => {
    const { container } = await renderScreen("sign-in");
    const form = container.querySelector("form");
    expect(form).not.toBeNull();
    expect(form!.getAttribute("method")?.toLowerCase()).toBe("post");
  });

  it("is never a GET form, which is the shape that leaks", async () => {
    const { container } = await renderScreen("sign-up");
    expect(container.querySelector("form")!.getAttribute("method")?.toLowerCase()).not.toBe("get");
  });

  // The hydration guard must not be implemented as a button that is disabled forever.
  it("offers a usable submit button once hydrated", async () => {
    await renderScreen("sign-in");
    expect((screen.getByTestId("btn-auth-submit") as HTMLButtonElement).disabled).toBe(false);
  });
});

describe("outside local mode", () => {
  it("names the server setting that would give it a form", async () => {
    await renderScreen("sign-in", "mock");
    expect(screen.getByTestId("auth-wrong-mode").textContent).toContain("WHEEL_AUTH_MODE=local");
  });
});
