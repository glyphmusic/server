# Glyph server 0.17.4 - 2026-12-14

- The new `GET /v1/profile/activity` feed lists incoming follows and when both people first followed each other. Blocked people and private profiles are left out.
- Admin accounts now report whether a profile is private, and an account keeps its last seen time when a device is signed out. Apply D1 migration `0035_account_activity.sql` before updating the Worker.
