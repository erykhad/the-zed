# GitHub through its API from the local Zed process

Zed shows and acts on GitHub pull requests by calling GitHub's API itself, from the Zed process on this computer, with a token it finds on this computer: one saved in the keychain, `GH_TOKEN` or `GITHUB_TOKEN` (or the enterprise variables for GitHub Enterprise hosts), or the token `gh auth token` prints. Requests go through Zed's HTTP client. Branch, upstream and remote data come from the repository state Zed already syncs, so there are no new `remote_server` requests. We chose this because it works the same for local, SSH, WSL and container projects with nothing installed or signed in on the remote machine, and because one GraphQL request can read the state, checks and **Review Conversations** of several branches at once. GraphQL is used for reads and changes, and REST only where GraphQL has no equivalent: creating a pull request, job logs and comparing commits.

## Considered Options

- **Running `gh` for every call.** It handles sign-in and Enterprise hosts already. Rejected because `gh` would have to be installed and signed in wherever the project lives, including every remote machine, and every request would cost a process.
- **A GitHub App with webhooks.** Pushed events instead of polling. Rejected because it needs a hosted backend to receive the webhooks, and the fork has no hosted services.

## Consequences

- Freshness comes from polling and triggers: window focus, pushes, the end of an agent turn and timers. Zed waits out GitHub's rate limits instead of retrying.
- A token from a github.com environment variable is sent only to `github.com` and `*.ghe.com`, never to another host taken from a remote URL.
- Agents still use `gh` themselves when they create or edit a pull request. That runs where the agent runs, so on the remote machine for remote projects.
