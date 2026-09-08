// PM2 process file for the MonClub Discord bot.
//
// Build first (the binary is not built by PM2):
//   cargo build --release --features discord
//
// Then:
//   pm2 start ecosystem.config.cjs
//   pm2 logs monclub-discord
//   pm2 save
//
// `cwd` is pinned to this file's directory because the binary reads `.env`,
// `users.json` and writes `logs/` relative to the working directory.

const path = require("node:path");

module.exports = {
  apps: [
    {
      name: "monclub-discord",
      script: path.join(__dirname, "target/release/monclub-discord"),
      cwd: __dirname,
      interpreter: "none",
      exec_mode: "fork",
      instances: 1,
      autorestart: true,
      restart_delay: 10000,
      max_restarts: 10,
      min_uptime: "30s",
      // The bot loads `.env` itself via dotenvy; only PM2-level defaults go here.
      env: {
        RUST_LOG: "info",
      },
      // The bot mirrors its own rotated logs to stdout, so PM2 only captures that stream.
      out_file: path.join(__dirname, "logs/pm2-monclub-discord.out.log"),
      error_file: path.join(__dirname, "logs/pm2-monclub-discord.err.log"),
      merge_logs: true,
      time: false,
    },
  ],
};
