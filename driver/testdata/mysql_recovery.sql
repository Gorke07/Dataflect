CREATE TABLE recoverysource.accounts (
  tenant_id INT NOT NULL,
  account_id INT NOT NULL,
  code VARCHAR(50) NOT NULL UNIQUE,
  PRIMARY KEY (tenant_id,account_id)
) ENGINE=InnoDB;
CREATE TABLE recoverysource.events (
  tenant_id INT NOT NULL,
  event_id INT NOT NULL,
  account_id INT NOT NULL,
  label VARCHAR(128) NOT NULL,
  note TEXT NULL,
  payload BLOB NULL,
  amount DECIMAL(45,20) NOT NULL,
  huge BIGINT UNSIGNED NOT NULL,
  PRIMARY KEY (tenant_id,event_id),
  CONSTRAINT event_account FOREIGN KEY (tenant_id,account_id)
      REFERENCES recoverysource.accounts(tenant_id,account_id) ON UPDATE CASCADE ON DELETE RESTRICT,
  CONSTRAINT event_label CHECK (CHAR_LENGTH(label)>0),
  INDEX event_label_index (label)
) ENGINE=InnoDB;
INSERT INTO recoverysource.accounts VALUES (1,1,'alpha'),(1,2,'beta'),(2,1,'gamma');
INSERT INTO recoverysource.events VALUES
 (1,10,1,'çağrı 🌊',NULL,X'00ff80',1234567890123456789012345.12345678901234567890,18446744073709551615),
 (1,11,2,'東京','',X'',-0.00000000000000000001,9223372036854775809),
 (2,1,1,'l''enregistrement','literal, "quoted"',NULL,0.1,17);
