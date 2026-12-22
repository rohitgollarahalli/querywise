# AI policy

You can use AI tools to help with code, tests and docs. A person stays in charge of every contribution.

- **A human runs it.** No fully autonomous AI agents. An agent must not open PRs, issues or comments without a person checking each one first. The repo's own bots, like Dependabot, are fine.
- **Read it.** Read every line before you open the PR, and be ready to explain any of it.
- **Test it.** Run the tests yourself and say in the PR how you checked the change.
- **Use your own words.** PR descriptions, issues and replies to reviewers should come from you, not be pasted from a chatbot. Translation and grammar help is fine.
- **Keep secrets out.** Don't paste API keys, database URLs with passwords, or real data into an AI tool.

If a PR doesn't show that it was read and tested, we'll add the `needs-explanation` label, say what's missing, and ask you to explain, in your own words, what the change does and how you checked it. Once you reply, we review it as usual. If we don't hear back within a week, or the reply doesn't answer the question, we'll close the PR with the `not-ready` label. You're welcome to open a new one. If this keeps happening, we may have to block the account under the [Code of Conduct](CODE_OF_CONDUCT.md).

If no person checks an agent's PRs, issues or comments before they're posted, we may close the PRs and issues and hide the comments straight away, without the `needs-explanation` label or the week's wait. If we got it wrong, tell us and we'll reopen it.
