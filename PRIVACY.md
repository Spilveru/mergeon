# Privacy Policy

_Last updated: January 1, 2027_

This policy covers **Mergeon**, the desktop Git client, and **`mergeon-watch`**, its optional companion for viewing repositories on another machine. Both are published at <https://github.com/Spilveru/mergeon>.

**In short:** Mergeon has no telemetry, analytics, advertising or automatic crash reporting, and there is no Mergeon server or Mergeon account. Your data stays on your computer, except for what is sent directly to the services described below. The maintainer does not receive it.

## What is stored on your computer

Mergeon keeps its data in one folder:

| System | Folder |
| ------ | ------ |
| Windows | `%APPDATA%\Mergeon` |
| macOS | `~/Library/Application Support/Mergeon` |
| Linux | `$XDG_CONFIG_HOME/Mergeon`, or `~/.config/Mergeon` |

It contains:

- **Settings and session:** your preferences, the names and paths of your recent and open repositories, workspaces, starred branches, open tabs (including terminal tabs) and unfinished commit messages. Terminal output is not saved.
- **GitHub accounts, if you sign in:** your username, display name, avatar address, account and installation identifiers, and access tokens.
- **Paired machines, if you use Remote Watch:** their name, address, pinned repositories and access credentials.
- **Undo copies:** a copy of the changes you discard, so that you can undo it. They are deleted when you close Mergeon; any left behind by a crash are cleaned up later.
- **Logs:** errors and crash details, which may include file paths or repository addresses. They are never sent automatically. If you attach them to a bug report, check them first.
- **Claude Code status, if you use it with Mergeon:** session identifier, folder, state and a short reason such as "Permission: Bash". Prompts and replies are not stored.

Downloaded updates are kept in a separate cache folder named `mergeon-updater`.

### Tokens and passwords

GitHub tokens and Remote Watch credentials are encrypted with AES-256-GCM. The encryption key is kept in your system's keyring: Windows Credential Manager, macOS Keychain or the Linux Secret Service. If the keyring is not available, new tokens are kept only in memory for that session.

Usernames and passwords you type for other Git servers are not saved by Mergeon. If you choose *Remember*, they are handed to the credential helper you configured in Git.

## What is sent over the network

Every service you connect to can see your IP address, as with any internet connection, and handles the data it receives under its own privacy policy.

- **Updates (GitHub):** installed copies check the project's GitHub releases when they start and every 4 hours. The request includes the Mergeon version, but no account, repository or device identifier. On Windows and with the Linux AppImage, a new version is also downloaded automatically. There is currently no setting to turn this check off.
- **Your Git remotes:** fetch, pull, push and clone connect to the servers configured in your repositories and send what Git needs, such as your commits and credentials. Mergeon also fetches the active repository automatically, every 10 minutes by default, while its window is focused. You can change or turn off auto-fetch in Settings.
- **GitHub, if you sign in:** Mergeon uses GitHub's API to sign you in, list your repositories, show pull requests, reviews and checks, and load avatars. Signing in with a device code requests the `repo` permission, which includes access to your private repositories.
- **Remote Watch, if you turn it on:** see below.

Links you click open in your browser. Programs you run with Mergeon, including Git, its hooks, your editor and anything started in the terminal (such as coding agents), may use the network under their own terms.

See [GitHub's privacy statement](https://docs.github.com/site-policy/privacy-policies/github-privacy-statement) for how GitHub handles data.

## Remote Watch and `mergeon-watch`

Remote Watch is off by default. It lets a computer you have paired view repositories on another machine, in read-only mode. The two machines connect directly through Tailscale or the local machine, without a Mergeon server.

- **What paired computers can see:** the repositories the host chooses to share, including file changes, commits, authors, branches and paths, and the status of Claude Code sessions in them if that is set up. In the `all` mode, they can also browse folders on the host.
- **What the host stores:** the name of each paired computer, session dates, and hashes of the access tokens, not the tokens themselves. With the default settings this is in the `remote-watch` folder inside the Mergeon data folder.

You can revoke a paired computer's access in **Settings → Remote Watch** on the host or, with `mergeon-watch`, by running `mergeon-watch sessions` and `mergeon-watch revoke <session-id>`.

## Deleting your data

- **GitHub account:** remove it in Mergeon to delete its stored tokens. To also withdraw the permission, revoke Mergeon in your [GitHub application settings](https://github.com/settings/applications), or delete your [personal access token](https://github.com/settings/tokens) if you used one.
- **Everything else:** close Mergeon and delete the data folder, the `mergeon-updater` cache folder and the `Mergeon` entry in your system's keyring. Uninstalling Mergeon does not delete the data folder.

## Changes and contact

Changes to this policy are published in this file, and its [history](https://github.com/Spilveru/mergeon/commits/main/PRIVACY.md) is public.

For questions, open an [issue](https://github.com/Spilveru/mergeon/issues). Issues are public, so please do not include personal data. To report a security problem privately, see [`SECURITY.md`](SECURITY.md).
