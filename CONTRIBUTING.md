# Contributing to Foundry PDM

Issues, pull requests and other contributions — code, tests, documentation,
packaging and CAD-connector work — are welcome.

Maintainers review issues and pull requests, and decide what is merged. A
pull request is not a guarantee of a merge: it may be asked for changes, split
up, or declined. Be ready to discuss the change in the pull request.

## Reporting an issue

Open a GitHub issue for a bug, a missing feature or a question about
behaviour. Keep one issue to one problem, and link it to related issues or
pull requests.

A useful report includes:

- The version you are running — shown on the System page, or in
  `CHANGELOG.md` — and how you run it: Docker, a package, or a self-hosted
  build.
- The steps that reproduce the problem, what you expected, and what happened
  instead.
- A relevant log excerpt, with secrets removed.

Never post passwords, API tokens, SMTP or Onshape credentials, private CAD
files, or company data in an issue. Security reports get the same rule: say
what is affected and how it matters, without credentials or data that would
expose other users.

## Pull requests

1. Fork the repository and branch from `main`. Keep the change focused: one
   fix or feature per pull request, linked to the issue it addresses.
2. Do not commit secrets, real company or CAD data, local configuration such
   as `.env`, or credentials for a test database.
3. Run the checks before opening the pull request:

   ```sh
   cargo fmt --all -- --check
   cargo clippy --workspace --all-targets --locked -- -D warnings
   cargo test --workspace --locked
   node --test crates/pdm-api/tests/web-ui.test.cjs
   ```

   These need Rust 1.90 or newer and Node.js 18 or newer. If a check cannot
   run in your environment, say which one and why in the pull request. The
   gated database test in `README.md` needs an isolated Postgres database;
   do not run it against a database holding real data.
4. Portal changes in `crates/pdm-api/static/` follow
   [`docs/ui-guidelines.md`](docs/ui-guidelines.md). Update the documentation
   the change touches, and add a `CHANGELOG.md` entry under **Unreleased**
   for user-visible behaviour.
5. Describe the change in the pull request: what it does, why, and what you
   tested. For a behaviour change, name the security or data implications
   (authorization, org isolation, audit, stored data) even when the answer
   is that there are none.

Do not push directly to `main`. Push to your fork and open a pull request.

## License

Foundry PDM is MIT-licensed; see [`LICENSE`](LICENSE). Contributions are
accepted under the same license. Keep existing license and copyright notices
in files you touch.
