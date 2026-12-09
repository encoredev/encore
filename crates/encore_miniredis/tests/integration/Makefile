MINIREDIS_RS_BIN = ../../../../target/release/encore-miniredis-server
TESTDATA = ../../testdata

.PHONY: test build clean

test: build redis_src/redis-server $(TESTDATA)/ca.crt $(TESTDATA)/server.crt $(TESTDATA)/client.crt
	PATH="$(dir $(abspath $(MINIREDIS_RS_BIN))):$(PATH)" INT=1 go test -count=1 -v -timeout 300s .

# The real Redis to compare against
redis_src/redis-server: get_redis.sh
	./get_redis.sh

clean:
	rm -rf redis_src nodes.conf dump.rdb

build:
	cd ../../../.. && cargo build --release -p encore-miniredis --features tls,lua --bin encore-miniredis-server

# Generate test TLS certificates if they don't exist.
$(TESTDATA)/ca.key:
	mkdir -p $(TESTDATA)
	openssl genrsa -out $@ 2048

$(TESTDATA)/ca.crt: $(TESTDATA)/ca.key
	openssl req -new -x509 -key $< -out $@ -days 3650 -subj "/CN=Test CA" \
		-addext "basicConstraints=critical,CA:TRUE"

$(TESTDATA)/server.key:
	mkdir -p $(TESTDATA)
	openssl genrsa -out $@ 2048

$(TESTDATA)/server.crt: $(TESTDATA)/server.key $(TESTDATA)/ca.crt $(TESTDATA)/ca.key
	openssl req -new -key $(TESTDATA)/server.key -subj "/CN=Server" \
		-addext "subjectAltName=DNS:Server" | \
	openssl x509 -req -CA $(TESTDATA)/ca.crt -CAkey $(TESTDATA)/ca.key \
		-CAcreateserial -out $@ -days 3650 \
		-copy_extensions copyall

$(TESTDATA)/client.key:
	mkdir -p $(TESTDATA)
	openssl genrsa -out $@ 2048

# The extension makes it an X.509 v3 certificate, the only kind rustls takes.
# OpenSSL before 3.2 signs a request without extensions as v1.
$(TESTDATA)/client.crt: $(TESTDATA)/client.key $(TESTDATA)/ca.crt $(TESTDATA)/ca.key
	openssl req -new -key $(TESTDATA)/client.key -subj "/CN=Client" \
		-addext "extendedKeyUsage=clientAuth" | \
	openssl x509 -req -CA $(TESTDATA)/ca.crt -CAkey $(TESTDATA)/ca.key \
		-CAcreateserial -out $@ -days 3650 \
		-copy_extensions copyall
