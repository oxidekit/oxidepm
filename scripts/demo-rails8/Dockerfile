FROM ruby:3.4-slim-bookworm AS rails-fixture

RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential git curl ca-certificates libyaml-dev libsqlite3-dev \
    pkg-config python3 util-linux procps minisign && \
    rm -rf /var/lib/apt/lists/* && \
    useradd --uid 1000 --create-home --shell /bin/bash app

USER app
ENV HOME=/home/app
WORKDIR /home/app
RUN gem install rails -v '~> 8.0.0' --no-document && \
    rails new shop --css=tailwind --database=sqlite3 --skip-git --skip-kamal \
        --skip-thruster --skip-docker

WORKDIR /home/app/shop
RUN <<'SH'
set -eu
test -f Gemfile.lock
test -x bin/jobs
if [ ! -f Procfile.dev ]; then
    printf '%s\n' 'The Rails generator did not create Procfile.dev. Top-level files:'
    ls -la
    exit 1
fi
cat Procfile.dev
test "$(cat Procfile.dev)" = "$(printf '%s\n' 'web: bin/rails server' 'css: bin/rails tailwindcss:watch')"

# Rails 8.0 passes quirks_mode to JSON.generate. JSON 3 rejects that option.
bundle add json --version '< 3'
bin/rails generate scaffold Task title:string
bin/rails generate job Ping
sed -i '/^  def perform/,/^  end/c\  def perform\n    Rails.logger.info "Performed PingJob"\n  end' app/jobs/ping_job.rb
sed -i '/^Rails.application.configure do$/a\  config.active_job.queue_adapter = :solid_queue\n  config.solid_queue.connects_to = { database: { writing: :queue } }\n  $stdout.sync = true\n  config.logger = ActiveSupport::TaggedLogging.new(ActiveSupport::Logger.new($stdout))' config/environments/development.rb
# Loading the named schema also purges the matching test database.
for env in development test; do
    sed -i "/^$env:\$/,+2c\\$env:\\n  primary:\\n    <<: *default\\n    database: storage/$env.sqlite3\\n  queue:\\n    <<: *default\\n    database: storage/${env}_queue.sqlite3\\n    migrations_paths: db/queue_migrate\\n" config/database.yml
done

bin/rails db:prepare
bin/rails db:schema:load:queue
test -s app/assets/builds/tailwind.css
printf '%s\n' 'jobs: bin/jobs' >> Procfile.dev
# Ruby's container image installs gems in its configured GEM_HOME.
printf 'GEM_HOME=%s\n' "$GEM_HOME" > .env
SH

FROM rails-fixture
USER root
COPY install.sh /opt/demo/install.sh
COPY local-bin/ /opt/demo/local-bin/
ARG OXIDEPM_VERSION
RUN <<'SH'
set -eu
export HOME=/root
if [ -n "$OXIDEPM_VERSION" ]; then
    install_tmp=$(mktemp -d /opt/demo/install.XXXXXXXX)
    trap 'rm -rf "$install_tmp"' EXIT
    mkdir -m 700 "$install_tmp/state"
    command -v minisign
    rc=0
    OXIDEPM_VERSION="$OXIDEPM_VERSION" INSTALL_DIR=/usr/local/bin \
        OXIDEPM_HOME="$install_tmp/state" TMPDIR="$install_tmp" \
        sh /opt/demo/install.sh > "$install_tmp/install.log" 2>&1 || rc=$?
    cat "$install_tmp/install.log"
    [ "$rc" -eq 0 ]
    grep -oF "Release signature verified for ${OXIDEPM_VERSION}" "$install_tmp/install.log" \
        > /opt/demo/source.txt
else
    install -m 0755 -t /usr/local/bin /opt/demo/local-bin/oxidepm \
        /opt/demo/local-bin/oxidepmd /opt/demo/local-bin/oxidepm-sandbox
    printf '%s\n' 'Local binaries' > /opt/demo/source.txt
fi
rm -rf /opt/demo/install.sh /opt/demo/local-bin
oxidepm --version
SH

COPY scenarios.py /opt/demo/scenarios.py
USER app
ENTRYPOINT ["python3", "-u", "/opt/demo/scenarios.py"]
