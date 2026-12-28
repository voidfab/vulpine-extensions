//! The help pages of `vulpine-frigate-relay`, as Python 3.9's argparse renders them at 80 columns.

pub const TOP_HELP: &str = concat!(
    "usage: vulpine-frigate-relay [-h] {run,probe,check,env-file,new-secret} ...\n",
    "\n",
    "vulpine-frigate-relay — Frigate's review alerts, signed, to the gateway's webhook\n",
    "intake.\n",
    "\n",
    "positional arguments:\n",
    "  {run,probe,check,env-file,new-secret}\n",
    "\n",
    "optional arguments:\n",
    "  -h, --help            show this help message and exit\n",
);
pub const TOP_USAGE: &str =
    "usage: vulpine-frigate-relay [-h] {run,probe,check,env-file,new-secret} ...\n";

pub const RUN_HELP: &str = concat!(
    "usage: vulpine-frigate-relay run [-h] [--env-file ENV_FILE] [--url URL]\n",
    "                                 [--mqtt-env MQTT_ENV]\n",
    "                                 [--topic-prefix TOPIC_PREFIX]\n",
    "\n",
    "optional arguments:\n",
    "  -h, --help            show this help message and exit\n",
    "  --env-file ENV_FILE\n",
    "  --url URL\n",
    "  --mqtt-env MQTT_ENV\n",
    "  --topic-prefix TOPIC_PREFIX\n",
);
pub const RUN_USAGE: &str = concat!(
    "usage: vulpine-frigate-relay run [-h] [--env-file ENV_FILE] [--url URL]\n",
    "                                 [--mqtt-env MQTT_ENV]\n",
    "                                 [--topic-prefix TOPIC_PREFIX]\n",
);

pub const PROBE_HELP: &str = concat!(
    "usage: vulpine-frigate-relay probe [-h] [--env-file ENV_FILE] [--url URL]\n",
    "\n",
    "optional arguments:\n",
    "  -h, --help           show this help message and exit\n",
    "  --env-file ENV_FILE\n",
    "  --url URL\n",
);
pub const PROBE_USAGE: &str =
    "usage: vulpine-frigate-relay probe [-h] [--env-file ENV_FILE] [--url URL]\n";

pub const CHECK_HELP: &str = concat!(
    "usage: vulpine-frigate-relay check [-h] [--env-file ENV_FILE] [--url URL]\n",
    "\n",
    "optional arguments:\n",
    "  -h, --help           show this help message and exit\n",
    "  --env-file ENV_FILE\n",
    "  --url URL\n",
);
pub const CHECK_USAGE: &str =
    "usage: vulpine-frigate-relay check [-h] [--env-file ENV_FILE] [--url URL]\n";

pub const ENV_FILE_HELP: &str = concat!(
    "usage: vulpine-frigate-relay env-file [-h] [--env-file ENV_FILE]\n",
    "\n",
    "optional arguments:\n",
    "  -h, --help           show this help message and exit\n",
    "  --env-file ENV_FILE\n",
);
pub const ENV_FILE_USAGE: &str =
    "usage: vulpine-frigate-relay env-file [-h] [--env-file ENV_FILE]\n";

pub const NEW_SECRET_HELP: &str = concat!(
    "usage: vulpine-frigate-relay new-secret [-h] --env-file ENV_FILE\n",
    "\n",
    "optional arguments:\n",
    "  -h, --help           show this help message and exit\n",
    "  --env-file ENV_FILE\n",
);
pub const NEW_SECRET_USAGE: &str =
    "usage: vulpine-frigate-relay new-secret [-h] --env-file ENV_FILE\n";
