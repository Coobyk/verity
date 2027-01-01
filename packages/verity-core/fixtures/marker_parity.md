# Marker parity fixture

Cases mirrored from `crates/verity-core/src/bridge.rs` (`extract_markers` tests).
The executable form of this fixture lives in
`packages/verity-core/marker_parity_tests.blood`.

| Case | Input | Expected |
| --- | --- | --- |
| remember | `Here you go.\n:::remember color = blue:::\nDone!` | clean `Here you go.\nDone!`; remember `("color", "blue")` |
| tell/spawn | `On it.\n:::tell scout: price check LIS:::\n:::spawn draft: write a haiku:::` | clean `On it.`; tell `("scout", "price check LIS")`; spawn `("draft", "write a haiku")` |
| malformed | `ok\n:::remember novalue:::\n:::tell nobody:::\n:::unknown x:::` | clean `ok`; no remember/tell/spawn |
| shutdown | `bye\n:::shutdown:::` | clean `bye`; exit `shutdown` |
| restart | `brb\n:::restart:::` | exit `restart` |
| reminders | `sure\n:::remind in 20m \| stretch:::\n:::remind tomorrow 09:00 \| standup:::` | clean `sure`; two reminder entries |
| remind cancel | `gone\n:::remind_cancel 42:::` | clean `gone`; cancel `42` |
| mcp link | `connect\n:::mcp_link:::\n:::mcp_link notion:::` | clean `connect`; link presets `[None, Some("notion")]` |
| silent (retired) | `:::silent:::` | dropped like an unknown marker; clean empty |
| split | `first\n:::split:::\nsecond` | clean unchanged; bubbles `["first", "second"]` |

Fence protection cases (clean equals `trim(input)`, no exit marker):

- ```` ```\n:::restart:::\n``` ````
- `~~~rust\n:::restart:::\n~~~`
- ```` ````text\n```\n:::restart:::\n```` ````
- `~~~\n```\n:::restart:::\n~~~`
- ```` ```\n```not a closer\n:::restart:::\n``` ````
- ```` ```\n:::restart::: ```` (unclosed fence)
- ````    ```rust\n:::restart:::\n   ``` ````
- `` `:::restart:::` ``
- ``Example: `:::restart:::` ``
- empty string

Restart cases that must yield exit `restart`:

- `:::restart:::`
- ```` ```rust\nexample\n```\n:::restart::: ````
- `~~~\nexample\n~~~~\n:::restart:::`
- ```` :::restart:::\n```\n:::shutdown:::\n``` ````
- ```` text with ``` inline\n:::restart::: ````
