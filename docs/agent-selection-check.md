# Checking agent and subscription choice on a real Mac

The automated half of this check is `crates/planloopd/tests/agent_selection_e2e.rs`. It
runs in CI with a stand-in for exeat. This page is the other half: the same checks on a
real Mac, in a test copy of Kip, with real sign-ins (planloop#127).

Do the sign-ins yourself in the test Kip. Nobody else types a password or a code for you.
A plan that was recently downgraded may hit its limits sooner or lose some models. That is
the plan, not Kip: write it down and move on.

## Before you start

- The test copy of Kip is running, with its own services (the test copy uses port 7879).
- Nothing in this copy is signed in yet. If something is, sign it out under
  Settings > Coding Agents first.
- Open a folder with a small git project in the test Kip for the coding checks.

## 1. Nothing signed in

Open the model picker.

- [ ] Claude Code, Codex, Grok Build and Antigravity each show, greyed out, with a reason
      that says to sign in, and a Sign In button.
- [ ] Nothing else shows as a subscription (no OpenCode, no local model under those groups).
- [ ] Settings > Coding Agents marks Claude Code as the default.
- [ ] No reason, card or error mentions Terminal commands, Docker, exeat or planloop.

## 2. One sign-in at a time

For each of Claude Code, Grok Build, Codex and Antigravity, in that order:

1. Settings > Coding Agents: add the agent if it isn't added, then Sign In and finish the
   sign-in in the browser.
2. Open the model picker.
   - [ ] That agent's models are now available; the others stay greyed out.
3. Start a new conversation, pick one of that agent's models, and send "Say hello and name
   the model you are".
   - [ ] The reply comes from that agent and names that model.
4. In the same conversation, ask for a small code change in the project folder (for example
   "add a README line saying hello").
   - [ ] The agent that did the work (shown on the work line) is the one you picked.

## 3. Default and fallback

1. With every agent signed in, pick nothing: start a new conversation that uses the default
   model, and ask for a small code change.
   - [ ] Claude Code does the coding.
2. Sign out of Claude Code (Settings > Coding Agents), then ask for another small change.
   - [ ] Grok Build does it.
3. Sign Claude Code back in.

## 4. Things that can't run

1. Remove one agent you're signed in to (Settings > Coding Agents > Remove keeps the
   sign-in), then open the picker.
   - [ ] It shows greyed out with a reason that says to add it, never a container error.
2. Set a conversation to an agent, then sign out of that agent and send a message.
   - [ ] Kip shows its "Sign in to … to continue" card. No other agent answers instead.
3. Add the agent back.

## What to send back

For each box that didn't tick: which step, what you saw, and a screenshot if it's on screen.
