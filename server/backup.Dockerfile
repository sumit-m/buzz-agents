# The backup tool (restic.sh builds it as buzz-backup:1): restic, and
# sqlite3 for consistent copies of the databases in Folders. restic may read
# every file (cap_dac_read_search, granted with --cap-add), so it backs up
# the stack's volumes and Folders as the admin user, who owns the repository.
FROM alpine:3.22
RUN apk add --no-cache restic sqlite libcap-utils \
  && setcap cap_dac_read_search=+ep /usr/bin/restic
