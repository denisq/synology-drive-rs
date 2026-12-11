# Living with SDrive: a stress-test plan

The goal: run SDrive on real work for a few months, find what breaks before it matters, and
retire the official Synology Drive Client only once SDrive has earned it. Move in three steps
and go to the next one only after a quiet period.

## Ground rules

- **One folder, one client.** Never let SDrive and the official client manage the same folder
  on the Mac. SDrive refuses the official client's own sync folders, but it cannot see other
  tools. Two clients may sync the same NAS folder into *different* Mac folders, but each
  change then travels twice; avoid that outside a short comparison.
- **Nothing is deleted outright.** Files removed on the Mac side by a sync go to `.trash/` inside
  the synced folder; files removed on the NAS go to the Drive recycle bin. A sync that would
  delete more than 20 items at once stops and asks (the task card shows **Allow Deleting N
  Items**). Empty `.trash/` by hand now and then.
- **Keep a second copy** of anything important (Hyper Backup, Time Machine, or a SDrive
  *backup* task, which never deletes on the NAS) until step 3 is behind you.

## Step 1 (weeks 1–2): a real folder that does not matter much

1. In SDrive: **New Task → Sync**. Mac folder: a new folder such as `~/SDrive/Trial` (tick
   *Allow a folder outside ~/SynologyDriveTest*). NAS folder: a new Drive folder such as
   `home/SDrive-trial`. SDrive only ever writes inside the NAS folder you pick.
2. Use it for everyday work: documents, downloads you want everywhere, a project folder.
3. Add a **Backup** task for a folder you care about (for example `~/Documents` →
   `home/Backups/Mac-Documents`, daily). Backups only add and update on the NAS.
4. Add an **On-demand** task for a large NAS folder you mostly browse (photos, archives). Its
   files appear in Finder under *Locations* and download when opened.

## Step 2 (weeks 3–6): take one folder over from the official client

1. In the official client, stop syncing one folder (remove it from its sync task, or use its
   selective sync), and wait until it says it is up to date.
2. In SDrive, create a sync task for the same NAS folder into a new Mac folder. If you copy
   the old local files there first, tick *The Mac folder already contains files* so they are
   merged rather than uploaded as new.
3. Use that folder normally for a few weeks.

## Step 3 (month 2 onwards): SDrive alone

1. Recreate the remaining official sync tasks in SDrive, one at a time.
2. In the official client, turn off *open at login* and quit it. Keep it installed for a month
   as a fallback.

## What to put it through

Each of these has bitten sync clients before. Try them on purpose in step 1:

- **Sleep and wake**, lid closed for a night; **Wi-Fi changes**; working **away from home**
  (SDrive falls back to QuickConnect's relay; it is slower, about 60 KB/s).
- **Big files** (a few GB): pull the network cable or close the lid mid-transfer. Files of
  4 MB and more continue where they stopped instead of starting over.
- **Many small files** (a `node_modules`, a photo import of thousands of files).
- **Renames and moves** of folders with many files, on the Mac and in DSM's web UI.
- **Edits on two sides at once** (Mac and another computer, or DSM): you should get a conflict
  copy named `name (conflict <computer> <date>).ext`, never a silent loss.
- **Office files** and apps that save through temporary files (Word, Excel, Keynote).
- **NAS restarts and DSM updates**; a **Mac restart** (SDrive starts in the menu bar on its own).
- **Logged out**: if DSM ends the session, task cards say *Logged out* with **Log In Again…**.

## What to watch

- **Menu bar dot**: 🟢 fine, 🟡 working, 🔴 needs you. The menu lists every task.
- **Activity → Recent changes**: every file SDrive moved, both ways. *Technical log* has the
  rest.
- **Weekly check**: `sdrive verify ~/SDrive/Trial` recomputes the MD4 of every local file and
  compares it with the NAS. It must report 0 mismatches.
- **Logs**: `~/Library/Logs/sdrive/` (one per task, kept under 5 MB each).

## When something looks wrong

1. Note the time and what you did. Don't "fix" it by hand yet: the state is the evidence.
2. Pause the task (task card → **Pause**).
3. Collect the task's log from `~/Library/Logs/sdrive/` and, if useful, run
   `sdrive --trace sync LOCAL REMOTE --dry-run` to see what SDrive would do.
4. Open an issue on GitHub with the log excerpt. Check it first for names you would rather keep
   private (the trace redacts tokens and passwords, not file names).
