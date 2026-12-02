# The agent's desktop as a container: Xfce on a private VNC socket, Chrome, cua-driver.
# Built by install.sh; the host talks to it with `docker exec` (DUET_TRANSPORT=docker).
FROM ubuntu:24.04
ENV DUET_CONTAINER=1 LANG=C.UTF-8
COPY guest-setup.sh /usr/local/sbin/guest-setup.sh
RUN chmod 755 /usr/local/sbin/guest-setup.sh \
 && /usr/local/sbin/guest-setup.sh install \
 && apt-get clean && rm -rf /var/lib/apt/lists/*
COPY docker/entrypoint.sh /usr/local/sbin/entrypoint.sh
RUN chmod 755 /usr/local/sbin/entrypoint.sh
HEALTHCHECK --interval=15s --timeout=5s --start-period=40s CMD test -S /home/hermes/.agent-desktop/rfb.sock
ENTRYPOINT ["/usr/local/sbin/entrypoint.sh"]
