# Contributing

For general contribution guidelines, PR requirements, and issue triage rules, see the [Kuadrant contributing guide](https://github.com/Kuadrant/.github/blob/main/CONTRIBUTING.md).

## Issue Policy

**Do not start work on an issue unless it has been assigned to you by a maintainer.**

Issues go through a triage and planning process before they are ready for contribution. Working on unassigned issues — whether manually or via AI coding agents — wastes your time and ours.

**Pull requests submitted against issues that are not assigned to you will be closed.**

If you're interested in contributing to an issue, leave a comment and wait for a maintainer to assign it to you before starting any work.

## Contributions

We welcome code and non-code contributions to our project. Non-code contributions can come in the form of documentation updates, bug reports, enhancement requests, and feature requests.

### Finding Issues to Work On

The best place to start is to look through our issues for [bugs](https://github.com/Kuadrant/limitador/issues?q=is%3Aopen+is%3Aissue+label%3Akind%2Fbug) and [good first issues](https://github.com/Kuadrant/limitador/issues?q=is%3Aopen+is%3Aissue+label%3A%22participation%2Fgood+first+issue%22). These are a great starting point for new contributors.

Remember: only work on issues that are assigned to you.

### Bug Reporting

If you found a bug, please submit an [issue](https://github.com/Kuadrant/limitador/issues/new) describing the problem. Include:

- Steps to reproduce the bug
- The Limitador version you are running
- The storage backend in use (`memory`, `disk`, `redis`, `redis_cached`)
- The limits file or configuration involved
- Any relevant logs or screenshots

### Enhancement Requests

If you want an enhancement of a feature or workflow, submit an [issue](https://github.com/Kuadrant/limitador/issues/new) describing the enhancement. Include:

- What you are wanting to see improved
- The current behavior
- The new behavior you wish to see

### Feature Requests

If you want to see a new feature, file an [issue](https://github.com/Kuadrant/limitador/issues/new) detailing the new feature. Include:

- What you are trying to achieve with the new feature
- What you will need
- Any relevant documentation or other information on the new feature

### Documentation

If there is documentation that is unclear or could use some improvements, please raise an issue or submit a pull request.

### Pull Requests

If you want to submit code changes to the project, here are some guidelines:

1. **Create a Branch**

   ```bash
   git checkout -b your-feature-branch
   ```

2. **Implement Your Changes**

   Make your code changes, ensuring that you follow the project's coding standards and best practices.

3. **Testing**

   Ensure your changes work correctly.

   Some tests require Redis running on `localhost:6379`:

   ```bash
   docker run --rm -p 6379:6379 -it redis:7
   ```

   Run the test suite with all features:

   ```bash
   cargo test --all-features
   ```

4. **Linting and Formatting**

   Ensure your code passes linting checks.

   ```bash
   cargo fmt --all -- --check
   cargo clippy --all-features --all-targets -- -D warnings
   ```

5. **Push and Open a Pull Request**

   ```bash
   git push origin your-feature-branch
   ```

   Go to the original repository and click **New Pull Request**. Fill in the PR description with the issue it fixes and your test plan.
