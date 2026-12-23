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

## Change or stop it

Click the status bar item to change the model, test it, or turn Pointer off everywhere or for one language.

## Where your code goes

To the model you chose, and nowhere else. If you chose a chain of models from your own config, it can go to any of them. With a model on your own computer it stays there. Files that tend to hold secrets, such as `.env`, are never sent. `pointer.disabledFiles` has the list.
