import assert from "node:assert/strict";
import { test } from "node:test";
import { planName } from "./account.ts";

test("planName names the plan an account reports", () => {
  const cases: [Record<string, unknown>, string][] = [
    [{ provider: "codex", id_token: { plan_type: "plus" } }, "plus"],
    [{ provider: "claude", organization_type: "claude_max", rate_limit_tier: "default_claude_max_20x" }, "Max 20x"],
    [{ provider: "claude", organization_type: "claude_max", rate_limit_tier: "default_claude_max_5x" }, "Max 5x"],
    [{ provider: "claude", organization_type: "claude_pro", rate_limit_tier: "default_claude_ai" }, "Pro"],
    [{ provider: "claude", organization_type: "claude_team" }, "Team"],
    [{ type: "claude", organization_type: "claude_enterprise" }, "Enterprise"],
    [{ provider: "claude", organization_type: "claude_future_plan" }, "claude_future_plan"],
    [{ provider: "claude", organization_type: "constructor" }, "constructor"],
    [{ provider: "claude", rate_limit_tier: "default_claude_max_20x" }, ""],
    [{ provider: "claude" }, ""],
    [{ provider: "codex", organization_type: "claude_max" }, ""],
  ];
  for (const [account, want] of cases) assert.equal(planName(account), want, JSON.stringify(account));
});
