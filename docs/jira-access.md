# Jira access — how to read the SS tickets

**Project:** `SS` (Stock-Speed) · **Epic:** SS-1 ("Getting started")
**Site:** `https://pintle.atlassian.net` · **Subdomain:** `pintle`

---

## The 404 you are probably hitting

`https://pintle.atlassian.net/browse/SS-1` working in a browser proves nothing about API
access. Three things cause a 404 or "cannot see the tickets", in order of likelihood:

**1. You are hitting the wrong REST base path.** Jira Cloud has two APIs and a 404 on one often
means the resource exists but the path is wrong:

```text
https://pintle.atlassian.net/rest/api/2/issue/SS-6          # v2 — use this
https://pintle.atlassian.net/rest/api/3/issue/SS-6          # v3 — also valid
https://pintle.atlassian.net/rest/api/latest/issue/SS-6     # 404 on Cloud
```

**2. You are treating it like Jira Server/Data Center.** This is **Jira Cloud** (the
`*.atlassian.net` hostname is the giveaway). Server/DC paths like `/rest/api/2/issue/...` with
different auth, or `/rest/auth/1/session`, do not apply. On Cloud the auth is a **bearer
token or HTTP Basic with an API token**, not a session cookie.

**3. You are searching a project you cannot see.** Jira hides projects the account has no
permission for, so `project = SS` can return nothing (or 404 on a specific key) while a
broader search returns results. `SS` is the correct key — confirmed working, since these
issues resolve.

## Quick check — is the site alive?

```bash
curl -s -o /dev/null -w "%{http_code}\n" https://pintle.atlassian.net/rest/api/2/myself
```

`200` means the site and path are right and only auth is missing. `404` means the path or the
tenant is wrong.

## The method that works: the `jira` MCP server

This project reads Jira through the **`jira` MCP server**, configured globally in
`~/.config/opencode/opencode.json`. It handles the REST API, auth and Cloud's quirks. You do
not need `curl`, and you should not build one-off REST calls for editing.

In an OpenCode session with the MCP loaded, the tools are available directly:

```js
tools.jira.jira_get_issue({
  issue_key: 'SS-6',
  comment_limit: 0,
})
```

Fields worth asking for: `summary`, `status`, `issuetype`, `description`, `priority`,
`parent`, `reporter`, `assignee`, `customfield_10016` (story points).

Useful calls:

| Tool | Use |
|---|---|
| `jira_get_issue` | One issue; `fields: "*all"` for everything |
| `jira_search` | JQL queries, e.g. `project = SS ORDER BY key ASC` |
| `jira_get_transitions` | The legal status moves for an issue |
| `jira_transition_issue` | Move it between statuses |
| `jira_add_comment` | Comment on a story |
| `jira_create_issue` | Create a story/epic |
| `jira_get_all_projects` | Confirm project keys and permissions |

### Reading a story's acceptance criteria

```js
const issue = await tools.jira.jira_get_issue({ issue_key: 'SS-6', comment_limit: 0 });
// issue.result.description is the full story text including acceptance criteria
```

**Do not work from a summary of a summary.** Read the description; the acceptance criteria are
the contract.

### Which transition IDs work

Verified on project `SS` (discovered via `jira_get_transitions`):

| Name | ID |
|---|---|
| To Do | `11` |
| In Progress | `21` |
| Done | `31` |

## Token / auth

The `jira` MCP server reads its token from the OpenCode config. **Never hardcode a token in a
script, a prompt, a Jira description, a PR body, or a commit message.** If the token is not
already configured in `~/.config/opencode/opencode.json`, ask Marcell for it — do not scrape it
out of a browser session.

One incident worth knowing: while diagnosing this same MCP setup, the `--jira-token` value got
printed into a transcript because the redaction regex missed the JSON layout. **Rotate it at
<https://id.atlassian.com/manage-profile/security/api-tokens>** if you have any doubt about
where the value has been visible.

## Rules for this project

1. **Do not mark stories Done.** Leave status changes to Marcell unless asked. When you finish,
   comment on the story with what you did and what you deferred.
2. **Leave SS-6 as it is.** It is `In Progress` deliberately, with a comment explaining that
   AC1 is unverified on the dev machine. Do not flip it to Done.
3. **Story points live in `customfield_10016`,** not only in prose.
4. **Markdown → ADF conversion is lossy.** `**bold**` may survive as escaped `\*\*bold\*\*`
   and `code` becomes `{{code}}`. Don't rely on it for meaning.
5. Verify after writing — read the issue back and confirm the field actually changed.