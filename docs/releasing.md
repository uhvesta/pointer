# Releasing pointer

`.github/workflows/release.yml` builds pointer for Apple silicon and Intel Macs, Linux (x86 and ARM) and Windows, installs the result with Homebrew on GitHub's machines, sets VS Code and Neovim up with it, and then puts it in up to four places:

| Where | What | What it needs |
| --- | --- | --- |
| GitHub releases | the programs, a `.vsix` for each system, checksums | nothing |
| [uhvesta/homebrew-tap](https://github.com/uhvesta/homebrew-tap) | `Formula/pointer.rb` | the secret `HOMEBREW_TAP_DEPLOY_KEY`, a key that opens only the tap |
| VS Code Marketplace | the extension | the variable `PUBLISH_TO_MARKETPLACE`, no secret |
| Open VSX, for VSCodium and Cursor | the extension | the variable `PUBLISH_TO_OPEN_VSX`, no secret after the first version |

A place that isn't set up is left out, and the rest goes on.

## A new version

```sh
node tools/release.mjs version 0.2.0
```

Commit that and merge it to `main`. The merge releases it. A merge that leaves the version as it is releases nothing.

The first version is the exception. Start it by hand, so that nothing goes public before somebody means it to:

```sh
gh workflow run release.yml -R uhvesta/pointer -f publish=true
```

The same command also finishes a release that is on GitHub but has not reached one of the other places, for example because that one was set up later. It sends the files that are on GitHub already, and skips a place that has them. Without `-f publish=true` it only builds and tries.

When GitHub has no Mac free, a job fails with "not acquired by Runner". `gh run rerun --failed` goes on from there.

## Set up once

### Homebrew

```sh
key=$(mktemp -d)/key
ssh-keygen -q -t ed25519 -N "" -C "pointer releases" -f "$key"
gh repo deploy-key add "$key.pub" -R uhvesta/homebrew-tap --title "pointer releases" --allow-write
gh secret set HOMEBREW_TAP_DEPLOY_KEY -R uhvesta/pointer < "$key"
rm "$key" "$key.pub"
```

### VS Code Marketplace

1. Sign in at <https://marketplace.visualstudio.com/manage> and create a publisher with the ID `uhvesta`. The ID has to be the `publisher` in `editors/vscode/package.json`, and can't be changed later.
2. Open that publisher, choose **Trusted Publishing**, then **Create**: repository owner `uhvesta`, repository `pointer`, workflow `release.yml`, environment empty.
3. `gh variable set PUBLISH_TO_MARKETPLACE -R uhvesta/pointer --body true`

GitHub then vouches for the workflow at each release, so there is no token to store or renew. See [Microsoft's guide](https://code.visualstudio.com/api/working-with-extensions/publishing-extension#publish-with-github-actions-and-trusted-publishing).

### Open VSX

1. Sign in at <https://open-vsx.org> with GitHub, link an Eclipse account, sign the Publisher Agreement, and make an access token. [Their guide](https://github.com/eclipse/openvsx/wiki/Publishing-Extensions) has the details.
2. The first version needs that token, on your own computer. `ovsx` asks for it, so it doesn't end up in your shell's history:

   ```sh
   npx ovsx login uhvesta
   npx ovsx create-namespace uhvesta
   gh release download -R uhvesta/pointer --pattern '*.vsix' --dir /tmp/pointer
   npx ovsx publish --packagePath /tmp/pointer/*.vsix
   ```

3. Claim the namespace as yours ([how](https://github.com/eclipse/openvsx/wiki/Namespace-Access)), then add a trusted publisher in Open VSX's settings: owner `uhvesta`, repository `pointer`, workflow `release.yml`.
4. `gh variable set PUBLISH_TO_OPEN_VSX -R uhvesta/pointer --body true`, and delete the token.

## Try it without releasing

```sh
gh workflow run release.yml -R uhvesta/pointer
```

A pull request that touches the release files does the same. The files are kept with the run as `release`.
