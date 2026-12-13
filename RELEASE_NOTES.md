# Glyph server 0.16.4 - 2026-12-13

- Count one confirmed marketplace install per synced account and expose the totals at `GET /v1/plugins/downloads` (cached five minutes). The app and the plugin directory show them next to GitHub stars. Local and unsynced installs stay out of the count.
- Apply D1 migration `0030_plugin_downloads.sql` before updating the Worker. It adds the download table and rebuilds live installs from the plugin mailbox.
- The web background draws its ASCII light in one blurred low-resolution grid at up to 24 fps. It uses less CPU and keeps the titlebar dots crisp.
