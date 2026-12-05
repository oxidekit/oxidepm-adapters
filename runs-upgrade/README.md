# Rolling upgrades

## What the manifest allows

The adapter may restart apps that opted in (`[apps.adapters.runs-upgrade]`) and
are not protected, and read status. It may replace files under the directory you
run it in. The lifecycle level would also allow stop and reload, and the code
sends neither. The adapter cannot start apps, delete apps, or change policy.
