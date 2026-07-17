# Set up pland

Install `pland` for the user on macOS or Linux.

1. Run the official installer:

   ```sh
   curl -fsSL https://raw.githubusercontent.com/flamboh/pland/main/install.sh | sh
   ```

2. If the installer reports that `~/.local/bin` is not on `PATH`, add it to the
   user's shell configuration and refresh the current shell environment.

3. Verify the installation:

   ```sh
   pland --version
   ```

4. Tell the user where `pland` was installed and whether verification passed.

Do not clone the repository or build from source unless the installer reports
that the user's platform is unsupported.
