# Tasks in an order made by hand

`welcome.team_capabilities.task_order` tells that the hub has it (over REST: `GET /api/v1/order` is not 404). There are
two orders, and neither changes the other:

- **A list's or board's** is the task's `rank`: one for everyone who sees the list. A private list has one person, so
  theirs alone. Owners and editors move tasks, viewers do not.
- **My day's** is each person's own (`order.day_ranks`). It leaves the task and its list as they are, so a viewer may.

Whether a person sees a view by hand or by due date is theirs too: `order.sorts`, by a list's id or `my_day`
(`manual`; `auto`, or missing: as before).

## A place

A `rank` is a text of `0-9A-Za-z`, 1 to 200 long, not ending in `0`, compared **byte by byte** (not by a language's
rules). Moving a task writes only its own rank, one between its two neighbours', so moves of different tasks never
collide and nothing is renumbered.

A task nobody moved has `rank: null`. Every client gives it the same place, from what it already has:

    13 digits of created_ms, zero-padded + the first 8 letters and digits of its id + "V"

Equal places: by id. To move a task:

1. Take the whole order of the list without it (tasks a filter hides too), and the neighbour above it on the screen.
2. The new rank is between that neighbour and the next larger one in the whole order. Add two random digits (the last
   not `0`) if it stays below the next: two people who fill one gap at once then get different places.
3. At the top: between nothing and the first. At the end: the place a task made now would have (or the last one's rank
   and `V` if that is larger), so tasks made later still come after it.

`web/src/lib/order.ts` is the reference, with its tests.

## On the wire

| | REST | `team` op | Told |
|---|---|---|---|
| Move a task | `POST /tasks/{id}/move` `{rank?, list_id?, column_id?}` | `task_move` with `task_id` | `task` to all who see it |
| Place in My day | `PUT /order/my-day/{id}` `{rank}` | `day_rank_set` with `task_id` | `team_order_changed` `{task_id, rank}` to the person |
| Sort of a view | `PUT /order/views/{view}` `{sort}` | `sort_set` with `view` | `team_order_changed` `{view, sort}` to the person |
| Read | `GET /order` `{sorts, day_ranks}` | `welcome.order` | |

`rank: null` takes the place away. A move needs no version: only the fields given change, so it loses nothing of an edit
made meanwhile, and the last of two moves of one task counts. Into another list the task loses its column unless one of
the new list's is given, and the person must be able to change both lists.

A device that was offline may send `rank` in `task` `op: "put"` as well: the newer put counts, as for its other fields.
A put without `rank` (an older app) leaves it. A rank that is not valid is ignored there, `422` elsewhere.

## Space default

Set ONDAERO_HUB_MANUAL_ORDER_SPACE_ID to a space ID to use manual order for every accessible list in that
space unless the caller has chosen a sort. This includes new boards, new members and accepted board guests.
The default is computed on load. Clearing the setting restores the normal fallback without changing ranks,
personal sort choices or My day. Clients receive effective sorts through GET /order, MCP and socket welcome.
