# Security policy

[Report a vulnerability privately](https://github.com/TogetherWeOwn/gannet-core/security/advisories/new)
to the maintainers of this repository. Do not open a public issue. Keep keys,
credentials, customer data and logs out of issues, pull requests and comments,
even if they look redacted.

## If sensitive information was exposed

These steps apply to customer records, raw logs, credentials and any other
private information.

1. Revoke or rotate exposed credentials immediately. If you cannot, alert
   the credential owner privately.
2. Remove public copies, including the post's edit history, wherever you can.
   Follow GitHub's [removal guidance](https://docs.github.com/en/authentication/keeping-your-account-and-data-secure/removing-sensitive-data-from-a-repository)
   for repository history.
3. Notify the affected data owner privately. For a real account or customer
   incident, follow the [private support instructions](SUPPORT.md). Use the
   vulnerability reporting link above only to report a software vulnerability.

In the appropriate private channel, describe where the exposure occurred,
what you removed and what still needs attention. Leave the data itself out.

## Supported versions

We aim to acknowledge reports within three working days. We support the latest
release and ship fixes in a new release. Older releases do not receive patches.

Changes to authentication, sessions, secrets, permissions, payments or public
access need careful review. Describe what you tested and any remaining gaps.
Keep credentials out of branches, commits and review material.
