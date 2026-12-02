---
title: Authenticate with Zed
description: "Sign in to Zed with your GitHub account."
---

# Authenticate with Zed

Signing in to Zed is not required, and no editor feature depends on it. Signing in shows your GitHub profile picture in the title bar's user menu.

## Signing In

Zed uses GitHub's OAuth flow to authenticate users, requiring only the `read:user` GitHub scope, which grants read-only access to your GitHub profile information.

1. Open the command palette (`cmd-shift-p` on macOS or `ctrl-shift-p` on Windows/Linux) and run {#action client::SignIn}. The title-bar Sign In button is hidden by default. Set `title_bar.show_sign_in` to `true` if you want that button back.
2. Your default web browser will open to the Zed sign-in page.
3. Authenticate with your GitHub account when prompted.
4. After successful authentication, your browser will display a confirmation, and you'll be automatically signed in to Zed.

**Note**: If you're behind a corporate firewall, ensure that connections to `zed.dev` are allowed.

## Signing Out

To sign out of Zed, you can use either of these methods:

- Click on the profile icon in the upper right corner and select `Sign Out` from the dropdown menu.
- Open the command palette and run the {#action client::SignOut} command.

## Title-bar Sign In button

The Sign In button is hidden by default (`title_bar.show_sign_in` is `false`). Signing in from the command palette still works. To show the button, set `title_bar.show_sign_in` to `true`. See [Visual Customization](./visual-customization.md).
