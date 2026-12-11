---
title: GitHub Pull Requests
description: See the GitHub pull requests of the checked-out branch and of each Thread in Zed.
---

# GitHub Pull Requests

Zed finds the GitHub pull request of the branch you have checked out and shows it as a badge next to the branch name at the bottom of the git panel. The badge shows:

- the state: draft, open, merged or closed
- the checks on the pull request's latest commit: pending, passing or failing
- in its tooltip, the review decision and whether the pull request can be merged

Click the badge to open the pull request on GitHub.

Each Thread row in the sidebar also shows a badge for the Thread's pull request: its number, colored by state, with the checks icon. A Thread that works in several repositories gets one pull request per repository; when it has more than one, the row shows a rollup such as "2 PRs", colored by the worst check state. Click a single badge to open the pull request on GitHub, or click the rollup to list each repository with its pull request, state and checks.

Zed calls GitHub's API itself, from Zed on this computer. That works the same for local projects and for SSH, WSL and container projects, with nothing installed or signed in on the remote machine.

## Connect GitHub

Zed needs a GitHub token on this computer, not on the remote machine. It uses the first one it finds:

1. A token saved in Zed for the host.
2. For `github.com` and `*.ghe.com`: the `GH_TOKEN` environment variable, then `GITHUB_TOKEN`.
3. For other GitHub Enterprise hosts: `GH_ENTERPRISE_TOKEN`, then `GITHUB_ENTERPRISE_TOKEN`.
4. The token of the [GitHub CLI](https://cli.github.com): `gh auth token --hostname <host>`. Run `gh auth login` once to sign in.

A token from `GH_TOKEN` or `GITHUB_TOKEN` is never sent to a host other than `github.com` and `*.ghe.com`, so a repository whose remote points somewhere else can't capture it.

Without a token, Zed shows no badge.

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

## Freshness

Zed looks the pull requests of the checked-out branch and of each Thread up again:

- when a Zed window gains focus, at most once a minute
- right after you push from Zed
- every 2 minutes while the pull request is open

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
