"use client";

// Copyright Morgan Metz
// Licensed under the PolyForm Noncommercial License 1.0.0.
// See the LICENSE file or https://polyformproject.org/licenses/noncommercial/1.0.0

import { useState } from "react";
import { Button, Field, Input } from "@/components/ui";
import { toast, toastError } from "@/components/ui/toast";
import type { EngineApi } from "@/lib/api";
import type { VaultNode } from "@/lib/schema";

export const WHEEL_TOKEN_WARNING =
  "This looks like a Wheel API token. Anything on this board that can read this vault (agents, scripts, tools) can use the Wheel API as you, with your projects and data, until you revoke the token. Prefer a token made for this purpose, and revoke it when done.";

/**
 * A whole token anywhere in the value: `.env` lines, "Bearer …", JSON, multi-line pastes. 43 = 32
 * bytes, base64url unpadded. No left boundary, on purpose: a password input strips newlines, so a
 * pasted "line1\nwht_…" arrives as "line1wht_…", and a boundary would miss exactly that paste.
 */
const WHEEL_TOKEN = /wht_[A-Za-z0-9_-]{43}/;

/**
 * A Wheel API token, wherever it sits in the value, or a value still being typed that starts like
 * one. Values are write-only, so this is the only chance to check.
 */
export function looksLikeWheelToken(value: string): boolean {
  return WHEEL_TOKEN.test(value) || value.trimStart().startsWith("wht_");
}

function WheelTokenWarning({ value, testId }: { value: string; testId: string }) {
  if (!looksLikeWheelToken(value)) return null;
  return (
    <p className="text-micro text-[var(--danger)]" role="alert" data-testid={testId}>
      {WHEEL_TOKEN_WARNING}
    </p>
  );
}

/**
 * Vault values are write-only, and this panel is the proof rather than the promise: there is no
 * getter in the API client to call, so nothing here can render a secret even by mistake. What
 * comes back from the board is a list of KEY NAMES; the values only ever travel inwards.
 */
export function VaultPanel({
  node,
  api,
  onChanged,
}: {
  node: VaultNode;
  api: EngineApi;
  onChanged: () => void;
}) {
  const [key, setKey] = useState("");
  const [value, setValue] = useState("");
  const [saving, setSaving] = useState(false);

  const keys = node.config.keys ?? [];
  const keyError =
    key && !/^[A-Za-z_][A-Za-z0-9_]*$/.test(key)
      ? "Keys are letters, digits and underscore, starting with a letter."
      : null;
  const replacing = keys.includes(key);

  const save = async () => {
    setSaving(true);
    try {
      await api.putSecret(node.id, key, value);
      // Clear immediately: the value has left, and there is no reason for it to sit in a form.
      setKey("");
      setValue("");
      onChanged();
      toast(replacing ? `Replaced ${key}.` : `Stored ${key}.`);
    } catch (e) {
      toastError(e, "Couldn't store that secret.");
    } finally {
      setSaving(false);
    }
  };

  return (
    <>
      <p className="text-meta text-ink-dim">
        Agents with a read wire get these as environment variables at spawn, and can fetch one
        with <span className="ident">wheel secret get</span>. You can set a value; nobody — not
        the board, not this panel, not the API — can read one back.
      </p>

      <div>
        <p className="mb-1.5 text-micro font-medium text-ink-dim">
          Keys ({keys.length}) — replace or remove a secret
        </p>
        {keys.length ? (
          <ul className="border border-rule" data-testid="vault-keys">
            {keys.map((k) => (
              <li key={k} data-testid={`vault-key-${k}`} className="border-b border-rule last:border-b-0">
                <KeyRow name={k} node={node} api={api} onChanged={onChanged} />
              </li>
            ))}
          </ul>
        ) : (
          <p className="text-micro text-ink-faint" data-testid="vault-empty">
            No secrets yet. Whatever you add here is available to wired agents at their next start.
          </p>
        )}
      </div>

      {/* No input here carries a `name`, so a pre-hydration submit serialises nothing today. That
          is one attribute away from being false — adding name="value" for a password manager
          would put a vault secret in the query string, which is exactly how the sign-in form
          leaked a password. method="post" makes the dangerous default unreachable. */}
      <form
        method="post"
        className="flex flex-col gap-3 border-t border-rule pt-4"
        data-testid="vault-add-form"
        onSubmit={(e) => {
          e.preventDefault();
          if (key && value && !keyError) void save();
        }}
      >
        <Field label="Key" error={keyError}>
          <Input
            mono
            data-testid="inspector-vault-key"
            value={key}
            placeholder="STRIPE_API_KEY"
            onChange={(e) => setKey(e.target.value)}
          />
        </Field>
        <Field
          label="Value"
          hint={
            replacing
              ? `Replaces the value already stored under ${key}.`
              : "Sent once, encrypted at rest, never returned."
          }
        >
          <Input
            type="password"
            mono
            autoComplete="off"
            data-testid="inspector-vault-value"
            value={value}
            onChange={(e) => setValue(e.target.value)}
          />
        </Field>
        <WheelTokenWarning value={value} testId="vault-wht-warning" />
        <div className="flex justify-end">
          <Button
            type="submit"
            tone="primary"
            size="sm"
            data-testid="btn-vault-save"
            disabled={!key || !value || Boolean(keyError) || saving}
          >
            {saving ? "Storing…" : replacing ? "Replace secret" : "Store secret"}
          </Button>
        </div>
      </form>
    </>
  );
}

/**
 * One key, with its own write-only value field.
 *
 * Contract: multiple accounts per provider means one vault per account, so a vault holds a small
 * set of keys that get rotated in place. Making someone retype the key name to replace a value
 * they can see listed right there is the kind of friction that leads to typos and a second,
 * near-identical key nobody notices.
 *
 * There is no getter to call and no state that holds a value after it is sent — the field empties
 * itself, and what is stored is never rendered anywhere.
 */
function KeyRow({
  name,
  node,
  api,
  onChanged,
}: {
  name: string;
  node: VaultNode;
  api: EngineApi;
  onChanged: () => void;
}) {
  const [value, setValue] = useState("");
  const [saving, setSaving] = useState(false);
  const [removing, setRemoving] = useState(false);
  const [confirmRemove, setConfirmRemove] = useState(false);

  const remove = async () => {
    if (saving || removing) return;
    setRemoving(true);
    try {
      await api.deleteSecret(node.id, name);
      setValue("");
      setConfirmRemove(false);
      onChanged();
      toast(`Removed ${name}. Restart running agents to clear their inherited value.`);
    } catch (e) {
      toastError(e, `Couldn't remove ${name}.`);
    } finally {
      setRemoving(false);
    }
  };

  const save = async () => {
    if (!value || saving || removing) return;
    setSaving(true);
    try {
      await api.putSecret(node.id, name, value);
      setValue("");
      onChanged();
      toast(`Replaced ${name}.`);
    } catch (e) {
      toastError(e, `Couldn't store ${name}.`);
    } finally {
      setSaving(false);
    }
  };

  if (confirmRemove) {
    return (
      <div className="flex flex-wrap items-center gap-2 px-2.5 py-2">
        <p className="w-full text-micro text-ink-dim">
          Remove {name}? Restart running agents afterward to clear their inherited value.
        </p>
        <Button size="sm" disabled={removing} onClick={() => setConfirmRemove(false)}>Cancel</Button>
        <Button size="sm" tone="danger" disabled={removing} onClick={remove}
          aria-label={`Confirm removal of ${name}`}>
          {removing ? "Removing…" : "Remove secret"}
        </Button>
      </div>
    );
  }

  return (
    <div className="flex flex-col gap-1 px-2.5 py-1.5">
      <div className="flex items-center gap-2">
        <span className="ident w-[38%] shrink-0 truncate text-micro text-ink" title={name}>
          {name}
        </span>
        <Input
          type="password"
          mono
          autoComplete="off"
          placeholder="new value"
          aria-label={`New value for ${name}`}
          data-testid={`vault-value-${name}`}
          value={value}
          onChange={(e) => setValue(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              e.preventDefault();
              void save();
            }
          }}
        />
        <Button
          size="sm"
          tone="ghost"
          data-testid={`btn-vault-set-${name}`}
          disabled={!value || saving || removing}
          onClick={save}
        >
          {saving ? "…" : "Set"}
        </Button>
        <Button size="sm" tone="danger" aria-label={`Remove ${name}`} disabled={saving || removing}
          onClick={() => setConfirmRemove(true)}>
          Remove
        </Button>
      </div>
      <WheelTokenWarning value={value} testId={`vault-wht-warning-${name}`} />
    </div>
  );
}
