FROM ubuntu:latest

RUN apt-get update && apt-get install curl

RUN cd /tmp && wget http://example.com/thing.tar.gz

RUN sudo chown -R root:root /tmp

CMD ["bash"]
