# Pointer

Suggests your next edit as you type, with the model you choose.

## Start

1. Click **Pointer** in the status bar and choose a model. For a hosted one, paste your API key. It is kept in your system's password store.
2. Pointer tries the model at once, and says what is wrong if it does not answer.
3. Type.

## Keys

| Key | What it does |
| --- | --- |
| `Tab` | Take the suggestion, or go to the next place that needs a change |
| `Alt+→` | Take the next word |
| `Alt+↓` | Take the next line |
| `Esc` | Turn the suggestion down |
| `Alt+\` | Ask for a suggestion, or for a different one |

Say what you're building first, and every suggestion goes by it. Click Pointer in the status bar and choose **Goal**. Anything longer is edited as text, with **Pointer: Edit the Goal as Text**. A sentence or two is enough, such as "a todo server in Go, with SQLite in dev and PostgreSQL in prod". Then type, or make an empty file such as `main.go` and press `Tab`: pointer writes a first version of it for your goal, and goes on from there.

What your code and your latest edits say wins over the goal, so an old one does little harm. A goal belongs to the branch that you are on, and a new branch from there takes it along. After a week pointer asks whether it still holds. Goals are kept in `~/.config/pointer/goals.json`, never in your project, and nothing in a project can set one. Like your code, the goal is sent to the model that you chose.

You can write from the top down as well. Write `main.go` first, with calls to a config, a store and an API that don't exist yet, and `Tab` leads from one missing piece to the next. The hint names the file first, such as `Tab -> new file store/store.go`. The first `Tab` creates it and drafts what your code needs from it, the second takes the draft, and the next one goes on to the next piece. Undo takes back the draft and then the file, and closing a new file that is still empty removes it. Escape means not now: the offers come back when your code needs something more, or when you follow another one. The command **Pointer: Write What's Missing** goes to the next missing piece at any time. Pointer finds missing files in Go, TypeScript, JavaScript, Python, Rust, Java, Kotlin, Ruby and C, and leaves alone what looks like it comes from a library.

## Change or stop it

Click the status bar item to change the model, test it, or turn Pointer off everywhere or for one language.

## Where your code goes

To the model you chose, and nowhere else. If you chose a chain of models from your own config, it can go to any of them. With a model on your own computer it stays there. Files that tend to hold secrets, such as `.env`, are never sent. `pointer.disabledFiles` has the list.
