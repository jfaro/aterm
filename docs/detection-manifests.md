# Detection manifests

Detection manifests are defined at `manifests/<agent>.toml`.

Rules are tried from highest priority to lowest, and the first match determines status. If no rules match, an agent is considered `idle`.
Detection regions are `title`, `bottom(N)` or `screen`.
A rule matches when all of its `contains`/`regex` match, at least one `any`
entry matches, and no `not` entry matches.

Check new patterns against real screens with `aterm pane read <pane>`.
