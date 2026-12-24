# Repository instructions for AI agents and automation

## Owner authorization is required for branches and pull requests

- Do not create a new Git branch under any circumstances unless the repository owner explicitly instructs you to create one in the current conversation.
- Do not open, draft, or otherwise create a Pull Request under any circumstances unless the repository owner explicitly instructs you to create that Pull Request in the current conversation.
- A request to inspect, investigate, fix, implement, test, or continue work is **not** permission to create a branch or Pull Request.
- Do not infer permission from prior workflows, previous Pull Requests, tool defaults, or customary GitHub practices.
- Before any branch or Pull Request creation, require a clear, direct instruction from the owner. If no such instruction exists, stop before that action.
- Do not merge or close an existing Pull Request unless the owner explicitly instructs you to do so.
- When the owner authorizes work but does not authorize a new branch, work on the existing authorized target (normally `main`) without creating a branch or Pull Request. Never force-push or rewrite history.

## Persistent crawl data

- The `paida-data` GitHub Actions artifact is the persistent, real crawler database. It is repository-wide Actions data, not a Git branch file; a workflow run on `main` can restore an artifact produced by a run on another branch.
- The next successful Measure/Crawl run on `main` must restore the latest non-expired `paida-data` artifact, continue from it, and publish a new `paida-data` artifact associated with the `main` run.
- Keep real crawler data (`paida-data`) separate from synthetic Load Test data and artifacts. Never merge synthetic benchmark data into the real crawler database.
- Do not delete, overwrite manually, or replace the persistent crawler artifact with an older snapshot without the owner's explicit instruction.
