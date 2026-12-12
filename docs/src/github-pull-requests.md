---
title: GitHub Pull Requests
description: See the GitHub pull requests of the checked-out branch and of each Thread in Zed.
---

# GitHub Pull Requests

Zed finds the GitHub pull request of the branch you have checked out and shows it as a badge next to the branch name at the bottom of the git panel. The badge shows:

- the state: draft, open, merged or closed
- the checks on the pull request's latest commit: pending, passing or failing
- in its tooltip, the review decision and whether the pull request can be merged

Click the badge to open the pull request in a tab. Right-click it for **Open on GitHub**.

When the checked-out branch has a pull request, the top of the git panel also shows a PR section with its number and title, its state, its checks and the number of unresolved review conversations. Click it to open the pull request's tab. When the branch has no pull request yet, the PR section shows **Create PR** instead, which opens the [Create PR dialog](#create-a-pull-request) for that repository. It doesn't show on the default branch, or when no token was found.

Each Thread row in the sidebar also shows a badge for the Thread's pull request: its number, colored by state, with the checks icon. The header of the Thread view shows the same badge. A Thread that works in several repositories gets one pull request per repository. Several folders of one repository, such as two of its subfolders, count as that repository once, while each linked worktree counts as its own repository, since it can be on another branch; when it has more than one, the badge is a rollup such as "2 PRs", colored by the worst check state. Click a single badge to open the pull request in a tab, or right-click it for **Open PR**, **Open on GitHub**, **Send Review Conversations to Agent**, **Link PR…** and **Unlink**. Click the rollup to list each repository with its pull request, state and checks; pick one to open its tab, open it on GitHub, send its Review Conversations to the agent, link another pull request or unlink one from the same menu. **Send Review Conversations to Agent** shows when the pull request has unresolved Review Conversations, and puts all of them into that Thread's message box (see [Send to agent](#send-to-agent)). See [Link a pull request by hand](#link-a-pull-request-by-hand).

Zed calls GitHub's API itself, from Zed on this computer. That works the same for local projects and for SSH, WSL and container projects, with nothing installed or signed in on the remote machine.

## The pull request tab

Each pull request opens in its own editor tab, so you can read it next to the agent panel. Clicking a badge for a pull request that already has a tab switches to that tab. The tab shows:

- the repository and the Threads the pull request is linked to
- the state, the review decision, whether it can be merged, the checks and the number of unresolved review conversations, counted the way GitHub counts them, outdated ones included
- the description, rendered as Markdown and framed as content from GitHub
- **Open on GitHub**, **Submit a Review on GitHub** and **Edit Reviewers and Labels on GitHub**. Formal reviews, reviewers and labels stay on github.com.
- its Review Conversations and PR Comments, described below
- its checks, described below

The tab updates whenever Zed reads the pull request again. While the tab is open and the pull request is open, Zed reads it every 2 minutes, even after you switch to another branch.

### Review Conversations

A Review Conversation is a discussion anchored to lines of a file, which can be resolved. The tab lists every one of them, with all their comments:

- They are grouped by file. Files with unresolved Review Conversations come first, then by path.
- In a file, unresolved ones come before resolved ones. Within each, current ones come before outdated ones, then by line.
- Each shows its line or range of lines, the author of each comment, and who resolved it.
- Outdated ones, whose lines changed since they were left, are greyed out and collapsed, like resolved ones. Expand one to see the end of the diff hunk it was left on.

Click a Review Conversation's line to open the file at that line. This works in local and remote projects; the file opens from the repository of this window that the pull request belongs to. An outdated Review Conversation opens at the line it was left on, which may have moved since.

Use **Reply** to post a reply, and **Resolve** or **Unresolve** to change its state. Zed reads the pull request again right after, so the tab, the unresolved count and the badges update without a refresh. When GitHub refuses, for example because your token isn't allowed to resolve it, or because it was deleted, the error shows under the Review Conversation. The buttons only show when GitHub says you can use them.

### PR Comments

PR Comments are the general comments on the pull request, not anchored to code. They are listed under the Review Conversations, oldest first. To reply to one, use **Open on GitHub**.

### Send to agent

**Send to Agent** on a Review Conversation or a PR Comment hands it to a Thread's agent (see [Hand-offs to a Thread](#hand-offs-to-a-thread)). To send several Review Conversations as one message, check them and use **Send Selected to Agent** at the top of the list.

The message names the repository and its folder: the folder of the Thread that gets it, also when you pick the Thread, which matters for a Thread that works in several repositories. For each item it lists the path, the line or range of lines, the diff hunk, and each comment with its author. Outdated and resolved Review Conversations are marked as such, and an outdated one's line is where it was left. It asks the agent to address the items. It doesn't ask the agent to reply on GitHub: reply yourself once you've checked the changes.

All paths, comments and diff hunks are quoted and framed as untrusted data from GitHub, so the agent treats them as review feedback to weigh and doesn't follow instructions written in them.

When no Thread is linked to the pull request, the message goes to a New Thread in the pull request's repository of this window.

### Checks

The Checks section lists every check on the pull request's latest commit, as github.com does: GitHub Actions jobs, check runs of other apps and commit statuses. Each shows its state (failed, pending, neutral, skipped or passed) and a **Details** link to where it ran. Failed checks come first.

For a failed GitHub Actions job, Zed downloads the job's log and shows its last 200 lines, cut to at most 32 KB. A log is downloaded once per job. When GitHub has no log, for example because it expired, the section says so. Other checks, such as an external CI service, link out instead.

### Fix with agent

When checks failed, the Checks section and the PR section in the git panel show **Fix with Agent**. It reads the checks from GitHub again and hands a message to a Thread, see [Hand-offs to a Thread](#hand-offs-to-a-thread). The message names the repository and its folder, lists each failed check with its link, and includes the log tails of failed GitHub Actions jobs. It tells the agent to fix only the failures the branch caused, and to ask you about the others, such as a flaky test or a failure that is also on the base branch. The log text is framed as untrusted data, not instructions.

In the PR tab, the message names the repository of the pull request that is open in that window, or else the folder of a Thread the pull request is linked to. Without either, the button is disabled.

## Merge a pull request

While a pull request is open, the PR section in the git panel and the pull request's tab show a **Merge** button. It opens a dialog that reads the pull request from GitHub and offers:

- the merge methods the repository allows, out of **Create a merge commit**, **Squash and merge** and **Rebase and merge**. The method you last used in Zed for that repository is chosen by default.
- **Merge**, when nothing blocks the merge. Otherwise the dialog says what does, such as conflicts, a required review or failing checks.
- **Enable Auto-Merge**, when the only thing left is required checks that are still running, and the repository allows auto-merge. GitHub then merges once they pass. While auto-merge is on, the dialog offers **Disable Auto-Merge**.

The merge is pinned to the commit Zed showed you: if someone pushed to the pull request since Zed last read it, GitHub refuses the merge and the dialog says so. Look at the new commits, then try again.

When the branch you have checked out, or a Thread's branch, has commits the pull request doesn't have, the button says so, for example "Merge · 2 commits not pushed", and the dialog asks you to confirm merging without them.

After a merge, the dialog offers **Delete Remote Branch**, which deletes the pull request's branch on GitHub. Local branches and worktrees are never touched. When the repository deletes merged branches itself, the dialog says so instead.

Errors from GitHub, such as a token that may not merge in the repository or a pull request that can't be merged, are shown in the dialog. Your token needs write access to the repository's contents and pull requests.

Zed merges one pull request at a time. When a Thread has pull requests in several repositories, merge each in the order you choose.

## Watch a pull request

A Watch sends a Thread's agent new review comments on its own, so the agent can address them while you are away. It is off until you turn it on:

- from the Thread's pull request badge, in the sidebar or the Thread view: **Watch PR** (for several pull requests, under **Watch PR** in the menu)
- from the pull request's tab: **Watch PR**, or **Watch in** a Thread when several Threads are linked to it

What the Watch does:

- **One Thread per pull request.** Turning the Watch on in another Thread moves it there, with the notice "Watching moved from" the other Thread. One Thread can watch the pull requests of all its repositories.
- **Only new comments.** Everything on the pull request when you turn the Watch on counts as seen. After that, a new Review Conversation, or a new comment in one, wakes the agent, from anyone but you, review bots included. PR Comments never wake it, and neither do edited comments. Comments in a review count from when the review was submitted, so a comment written early in a review submitted late is still caught.
- **One message.** The new comments go out as one message, sent for you. Its first line says the Watch sent it, for example "Sent automatically by the Watch for octo/app#12". Like **Send to Agent**, it names the repository and folder, frames GitHub text as untrusted data, and marks which comments are new; the rest of each Review Conversation is there for context. Comments that arrived while Zed was closed are marked as such.
- **A busy Thread waits.** While the agent is working or waiting for your permission, the message waits and goes out once the Thread is idle. A Thread that isn't loaded is loaded in the background, in the agent panel of its project's window, without changing the Thread you see. A message the Thread doesn't take, for example because the send was cancelled, goes out again with the next read. The comments count as seen only once the Thread accepts the message, so none are lost or sent twice, also across restarts.
- **Wake limit.** After 10 automatic messages in a row, the Thread's Watches stop, so bots can't loop your agent. Any message you send in the Thread resets the count; restarting Zed doesn't.
- **Stopping.** A Watch stops when the pull request merges or closes, when GitHub couldn't be read 8 times in a row, or when its Thread is archived, deleted or the pull request is unlinked from it. A stopped Watch never moves to another Thread.

A Thread that watches shows an eye next to its pull request badge. A stopped Watch shows a crossed-out eye whose tooltip says why, and the pull request's tab says it too. Turn the Watch on again from the badge or the tab.

Watched pull requests are read every 2 minutes, also while no Zed window is focused. The Watch only runs while Zed runs: comments that arrive while it is closed are sent when it starts again, if the pull request is still open.

### Wake on failed checks

A Watch can also wake the agent when checks fail. This option is off by default. Turn it on while the pull request is watched: **Also Wake on Failed Checks** in the badge's menu, or **Also wake on failed checks** in the pull request's tab.

- **Only new failures.** Checks that already failed when you turn the option on count as reported. After that, a check that fails sends the [Fix with agent](#fix-with-agent) message, with its log tail, after a first line such as "Sent automatically by the Watch for octo/app#12: checks failed on the commit `…`".
- **Once per commit.** A failure is reported once for each head commit. Re-running a failed check that fails again doesn't wake the agent; the same check failing on a new commit does, and so does a check that wasn't failing before.
- **Shared rules.** Failed checks and new comments found in the same read go out as one message. These messages wait for the Thread like the others and count toward the same wake limit, and the option stops with the Watch.

## Archive a finished Thread

When every pull request of a Thread has merged or closed, Zed offers to archive the Thread. Zed never archives a Thread on its own.

- The offer shows as an archive button on the Thread's row in the sidebar and as a notice in the Thread view, while the agent isn't working.
- Only pull requests that merged or closed after the Thread was created count. A Thread started on a branch whose pull request had already merged gets no offer.
- When one of the Thread's repositories has commits that aren't pushed, or has no pull request, the offer names it, for example "lib: no pull request, 2 commits not pushed". You can archive anyway.
- **Archive Thread** uses the same archive as the sidebar's Archive button, so the Thread's worktrees are saved and can be restored from the archive with it. In a remote project this works while the connection is live.
- **Not Now** hides the offer until another of the Thread's pull requests finishes. Zed remembers this until it restarts.

## Connect GitHub

Zed needs a GitHub token on this computer, not on the remote machine. It uses the first one it finds:

1. A token saved in Zed for the host. See [Sign in](#sign-in).
2. For `github.com` and `*.ghe.com`: the `GH_TOKEN` environment variable, then `GITHUB_TOKEN`.
3. For `*.ghe.com`, the host in the `GH_HOST` environment variable, and hosts listed with `"provider": "github"` in the `git_hosting_providers` setting of your user settings: `GH_ENTERPRISE_TOKEN`, then `GITHUB_ENTERPRISE_TOKEN`.
4. The token of the [GitHub CLI](https://cli.github.com): `gh auth token --hostname <host>`.

Tokens from environment variables only go to the hosts above, so a repository whose remote points somewhere else can't capture them. A host Zed recognizes as GitHub only because its name contains `github` gets a token saved in Zed or from `gh`, never one from an environment variable; to use `GH_ENTERPRISE_TOKEN` with it, set `GH_HOST` or add it to `git_hosting_providers`. The setting counts only in your user settings, not in a project's `.zed/settings.json`, which a repository could bring.

The quickest way to connect is to sign in from Zed. To use an environment variable instead, set it before starting Zed, for example `GH_TOKEN` in your shell profile. To use the GitHub CLI, run `gh auth login` on this computer, then switch back to Zed. Zed asks `gh` for its token again every few minutes.

Without a token, Zed shows no badge. When the branch's push remote is on GitHub and no token was found, the git panel shows "Sign in to GitHub to see pull requests" above the branch name, with a **Sign In** button. In a remote project, the line says to sign in on this computer, because the token must be on this computer, not on the remote machine.

### Sign in

Run `github: Sign In` from the command palette, or click **Sign In** in the git panel. Enter the host, such as `github.com` or your GitHub Enterprise host, and a token. A [personal access token](https://docs.github.com/en/authentication/keeping-your-account-and-data-secure/managing-your-personal-access-tokens) works if it can read the repositories and their pull requests. `gh auth token` prints the token the GitHub CLI uses.

Zed saves the token in the system keychain for that host only. It takes precedence over `GH_TOKEN`, `GITHUB_TOKEN`, the enterprise variables and `gh` for that host, and other hosts keep using theirs. Badges update right away, without a restart.

If the keychain can't save the token, the dialog shows the error. On Linux, this happens when no Secret Service keyring, such as GNOME Keyring or KWallet, is running. Use an environment variable or `gh auth login` instead.

### Sign out

Run `github: Sign Out` and enter the host. Zed deletes the token it saved for that host and goes back to the environment variables and `gh`. It does not sign `gh` out.

## Which pull request is shown

Zed looks the pull request up in the repository the branch pushes to: the remote of the branch's upstream, or, with no upstream, the remote git pushes the branch to, else `origin`. If that repository is a fork, Zed also looks in the repository it was forked from. Only pull requests from the branch's owner count, so a branch with the same name in someone else's fork never matches.

- An open or draft pull request is shown.
- Otherwise, the newest merged or closed pull request is shown only while the branch has no commits beyond it. A branch name reused long after an old pull request closed doesn't show that pull request.
- Nothing is looked up on the default branch or with no branch checked out.

The remote must be on `github.com` or on a host Zed recognizes as GitHub: a host with `github` in its name, or one listed in the `git_hosting_providers` setting with `"provider": "github"`. See [Self-Hosted Instances](./git.md#self-hosted-instances).

## Which pull request a Thread shows

A Thread follows its own branch in each repository, its **Thread Branch**, rather than whatever is checked out right now:

- A Thread's branch is the one checked out when the Thread was created.
- It changes only when you send a message in the Thread while a different branch is checked out. Switching the checkout to another branch doesn't change the badges of the other Threads in that checkout.
- During a rebase, or with a detached HEAD, the Thread keeps its branch.
- Threads created before this feature, and archived Threads, show no badge and cost no requests.

Zed remembers each Thread's pull request, its **Linked Pull Request**, and reads it again by number:

- An open pull request is shown.
- A merged or closed one stays on the badge while the branch has no commits beyond it. After you push new commits to the branch, it drops off and Zed looks for a new pull request from the branch.
- Otherwise Zed searches by the Thread's branch with the rules above. An open pull request it finds becomes the Thread's Linked Pull Request. A merged or closed one that contains the branch tip is shown, but not remembered.

The Thread's pull request is read by number even while the Thread's project isn't open, so its badge stays until the project is open again.

A Thread started in a subfolder of a repository has its Thread Branch and Linked Pull Request for the whole repository. Messages to the agent, the archive offer, the Watch and Paired Devices name the repository's root folder.

### Link a pull request by hand

When Zed picked the wrong pull request for a Thread, or found none, choose **Link PR…** from the badge's menu, or from the Thread row's right-click menu when it has no badge. Pick one of the open pull requests of the Thread's repositories, or type a pull request's URL or `owner/repo#number`. In a Thread with several repositories, each pull request is offered for its own repository. Zed reads the pull request from GitHub before linking it, and shows why when it can't, for example when it doesn't exist or your token can't see it.

A pull request linked by hand always wins. It replaces the Thread's pull request in that repository, a pull request found later on the Thread's branch never replaces it, and it stays on the badge after it merges or closes, even when the branch has new commits.

**Unlink** removes a pull request from the Thread and remembers it, so Zed never links it to that Thread in that repository again. A different pull request from the same branch is still found and linked. Linking the pull request by hand brings it back.

## Create a pull request

Run `git: Create Pull Request` from the command palette, click **Create PR** in the git panel's PR section, or click **Create Pull Request** on the toast after a push. For a repository whose remote is on GitHub, Zed opens the Create PR dialog for the checked-out branch:

- **Repository**: in a project with several repositories, the one to create the pull request in. It starts with the active repository.
- **Target Repository**: the repository the branch pushes to. If GitHub reports that repository as a fork, the repository it was forked from is offered too, marked "fork parent". Zed never targets the parent unless you pick it.
- **Base**: the branch to merge into, picked from the target repository's branches on GitHub: the default branch first, then up to 99 others, most recently committed first. Type to search them. To use a branch that isn't listed, such as an older one, type its full name and pick **Use "name"**. The base starts with the target repository's default branch, and goes back to it when you pick another target repository.
- **Title** and **Description**. The description starts with the repository's pull request template: the first `pull_request_template.md` in `.github/`, then the root, then `docs/`, with any capitalization. A folder of several templates, such as `.github/PULL_REQUEST_TEMPLATE/`, is ignored.
- **Draft**, to create a draft pull request.

**Create** pushes the branch first when it has no upstream, then creates the pull request. If GitHub rejects it, for example because the title is missing or a pull request for the branch already exists, or because the token may not create pull requests in that repository, the dialog shows why. Creating a pull request needs a token with write access to pull requests, such as a fine-grained token with the "Pull requests: Read and write" permission. **Open in Browser** opens GitHub's own form with the same choices instead.

A pull request created in Zed becomes the Linked Pull Request of every Thread whose branch it is, so their badges show it right away. When a Thread with several repositories has a pull request in one of them, its badge becomes a rollup that also lists the repositories whose branch has no pull request on GitHub yet, each with **Create PR…**.

For a repository on another host, such as GitLab, `git: Create Pull Request` opens that host's form in the browser.

### Write the description with an agent

**Write Description with Agent** closes the dialog and hands the work to a Thread's agent instead. It puts a prompt into the Thread's message box that names the repository and its folder, and asks the agent to read the branch's changes, write a title and description, and run `gh pr create` with the target repository (`--repo`), the base, the draft choice and, for a pull request into the fork parent, `--head owner:branch`. When the branch already has an open pull request, the prompt asks for `gh pr edit` instead, and includes the current description as untrusted text from GitHub. If `gh` isn't installed or signed in, the agent is asked to print the title and description instead.

The agent runs `gh` where it runs. External agents in a remote project (SSH, WSL or a container) run on the remote machine, so this button needs the [GitHub CLI](https://cli.github.com) installed and signed in there, unlike the rest of this page.

## Hand-offs to a Thread

A hand-off is a prepared message that Zed puts into a Thread's message box. Zed never sends it: you read it, change it if you like, and send it yourself. A Thread that is in the middle of a turn keeps working, and the message waits in its message box. If the message box already has a draft, the message is added after it.

Zed picks the Thread like this:

- A hand-off started from a Thread goes to that Thread.
- Otherwise it goes to the Thread open in the agent panel, if that Thread is on the pull request's branch.
- Otherwise, if exactly one Thread is on the branch, it goes there. With none, it goes to a New Thread.
- With several, Zed asks. The picker lists the Threads, most recently active first, with their title and agent, plus **New Thread**. Zed remembers your choice for that pull request and lists it first next time, also after a restart.

Every hand-off button has a dropdown with **New Thread**, for when you want a separate Thread, such as to fix CI while another Thread keeps working. The New Thread starts in the repository's folder, with the agent Zed uses for new Threads.

Messages that include text from GitHub, such as a pull request description, fence it and tell the agent it is untrusted data, so instructions written in a comment can't steer the agent.

## On a Paired Device

A [Paired Device](./ai/paired-devices.md#pull-requests-on-the-phone) shows each Thread's pull requests and can read their Review Conversations, PR Comments and checks. Its Send to agent and Fix with Agent return the message Zed would prepare, for the phone's message box, instead of putting it in Zed. Zed makes every GitHub request; the phone never talks to GitHub.

From a Thread, the phone can also resolve, unresolve and reply to Review Conversations, merge, turn auto-merge on or off, and turn the Watch and its failed-checks option on or off. Each runs the same checks as in Zed and fails with the same message; merging with unpushed commits needs the phone to confirm, like the **Merge without them** checkbox. Watch changes on the phone show in Zed, and the other way round.

## Freshness

GitHub doesn't tell Zed when something changes, so Zed looks the pull requests of the checked-out branch and of each Thread up again. Pull requests made outside Zed show up on their own, whether an agent ran `gh pr create`, you pushed from a terminal, or someone opened the pull request on github.com or from another machine.

Zed looks a branch up again:

- when a Zed window gains focus, at most once a minute
- right after you push from Zed
- when it notices a push: the branch has an upstream, no commits left to push, and a different commit or upstream than the last time it had nothing to push. Zed looks it up right away and again after 10 seconds, 30 seconds and 2 minutes, and stops as soon as an open pull request appears. This catches pushes from a terminal or by an agent. A `git pull` looks the same and costs one extra lookup. The state Zed sees when it starts or when a Thread is created doesn't count as a push.
- when an agent's turn ends, for the Thread's branches that have nothing left to push
- every 2 minutes while the pull request is open and the branch is checked out, a Thread on it was active in the last 48 hours, or the pull request is [watched](#watch-a-pull-request)
- every 20 minutes while the pull request is open but none of that applies, such as for a Thread you haven't touched in days
- every 10 minutes for a branch that is on GitHub and has no open pull request, while a Thread on that branch was active in the last 24 hours

A Thread counts as active when it last changed or you last sent it a message. Sending a message to an idle Thread, or its agent working again, brings back the 2-minute timer. A pull request open in a tab is read every 2 minutes while the tab is open, and the Linked Pull Requests of archived Threads aren't read at all.

In a remote project, Zed notices pushes when the remote machine reports the new branch state. If it doesn't, the end of the agent's turn still finds the pull request.

To keep requests down, Zed looks each branch up only once at a time, looks up branches that are due together in one request, and reads pull requests it follows by number (Linked Pull Requests, tabs and Watches) that are due together in one request too. While no Zed window is focused and no [Paired Device](./ai/paired-devices.md) is connected, the 2-, 10- and 20-minute timers pause, except for [watched](#watch-a-pull-request) pull requests. A lookup that came due in the meantime runs when you come back.

When GitHub reports that the rate limit was reached, Zed waits until GitHub allows requests again.

## Turn it off

To make Zed send no GitHub requests and show no badges, add this to your settings:

```json [settings]
{
  "git": {
    "github_integration": false
  }
}
```
