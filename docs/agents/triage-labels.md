# Triage Labels

The skills speak in terms of five canonical triage roles. This file maps those roles to the actual label strings used in this repo's issue tracker.

| Label in mattpocock/skills | Label in our tracker | Meaning                                  |
| -------------------------- | -------------------- | ---------------------------------------- |
| `needs-triage`             | `needs-triage`       | Maintainer needs to evaluate this issue  |
| `needs-info`               | `needs more info`    | Waiting on reporter for more information |
| `ready-for-agent`          | `ready-for-agent`    | Fully specified, ready for an AFK agent  |
| `ready-for-human`          | `ready-for-human`    | Requires human implementation            |
| `wontfix`                  | `wontfix`            | Will not be actioned                     |

When a skill mentions a role (e.g. "apply the AFK-ready triage label"), use the corresponding label string from this table.

An issue that shows on some platforms only gets one label per affected platform: `platform:macos`, `platform:windows`, `platform:linux`. An issue on every platform gets none. The issue forms ask for the platform and `.github/workflows/issue-labels.yml` sets these labels from the answer. The same workflow adds `bug` or `feat` and `needs-triage` to an issue opened with a form's text outside the web form (`gh`, the API), which GitHub leaves unlabeled.

Edit the "Label in our tracker" column to match whatever vocabulary you actually use.
