FROM scratch
COPY bin/s4-prerender-stream /s4-prerender-stream
USER 65532:65532
EXPOSE 8080
ENTRYPOINT ["/s4-prerender-stream"]
CMD ["--port","8080"]
